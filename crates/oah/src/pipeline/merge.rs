//! Merging packed chunk results into one transcript with absolute timestamps
//! (spec/audio-pipeline.md section 11).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::plan::SpanEntry;
use crate::transcribe::{Segment, Transcript, diarize};

const SAMPLE_RATE: f64 = 16_000.0;
/// Maximum overshoot past the packed chunk end that is clamped rather than failing alignment.
const MAX_END_OVERSHOOT_SECONDS: f64 = 1.0;
/// Maximum minor backward overlap between adjacent segments that is clamped monotonically.
const MAX_BACKWARD_OVERLAP_SECONDS: f64 = 0.5;
/// Tiny boundary sliver (150 ms) trimmed when a segment barely clips an adjacent excised span.
const SPAN_SLIVER_SAMPLES: f64 = 2_400.0;
/// Minimum span given to a degenerate zero-duration segment when room remains in the chunk.
const MIN_SEGMENT_MS: i64 = 10;
/// Maximum tokens inspected on each side of an overlap boundary during suffix-prefix deduplication.
const OVERLAP_TOKEN_WINDOW: usize = 48;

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
    /// Virtual timeline map for packed chunks. Empty means a single contiguous slice
    /// `[0, end_sample - start_sample)` -> `[start_sample, end_sample)`.
    pub spans: &'a [SpanEntry],
    /// Leading samples overlapping the immediately preceding chunk on a hard monologue split.
    pub overlap_prefix_samples: u64,
    pub result: &'a Stored,
}

pub struct Merged {
    pub transcript: Transcript,
    /// Timeline items, empty when the timestamps could not be kept.
    pub timeline: Vec<Value>,
    pub timestamp_source: Option<&'static str>,
    pub needs_alignment: bool,
}

#[derive(Debug, Clone, Copy)]
enum Correction {
    ChunkEndGuard {
        original_end_ms: i64,
        normalized_end_ms: i64,
    },
    MonotonicClamp {
        original_start_ms: i64,
        normalized_start_ms: i64,
    },
    MinSpan {
        original_end_ms: i64,
        normalized_end_ms: i64,
    },
}

/// Item of the merged timeline, in milliseconds.
#[derive(Debug, Clone)]
struct Item {
    start_ms: i64,
    end_ms: i64,
    text: String,
    speaker: Option<String>,
    chunk_index: usize,
    correction: Option<Correction>,
}

/// Round half to even, for millisecond values.
fn ms_round(ms: f64) -> i64 {
    ms.round_ties_even() as i64
}

fn effective_spans(chunk: &ChunkIn) -> Vec<SpanEntry> {
    if !chunk.spans.is_empty() {
        return chunk.spans.to_vec();
    }
    let len = chunk.end_sample.saturating_sub(chunk.start_sample);
    if len == 0 {
        return Vec::new();
    }
    vec![SpanEntry {
        packed_start_sample: 0,
        packed_end_sample: len,
        orig_start_sample: chunk.start_sample,
        orig_end_sample: chunk.end_sample,
    }]
}

/// Maps a packed sample position to its corresponding original sample position.
fn map_point_to_orig(spans: &[SpanEntry], packed_sample: f64) -> f64 {
    let Some(first) = spans.first() else {
        return 0.0;
    };
    let last = spans.last().unwrap();
    if packed_sample <= first.packed_start_sample as f64 {
        return first.orig_start_sample as f64;
    }
    if packed_sample >= last.packed_end_sample as f64 {
        return last.orig_end_sample as f64;
    }
    for (i, span) in spans.iter().enumerate() {
        let ps = span.packed_start_sample as f64;
        let pe = span.packed_end_sample as f64;
        if packed_sample >= ps && packed_sample <= pe {
            return span.orig_start_sample as f64 + (packed_sample - ps);
        }
        if packed_sample < ps && i > 0 {
            let prev = &spans[i - 1];
            let mid = (prev.packed_end_sample as f64 + ps) * 0.5;
            return if packed_sample < mid {
                prev.orig_end_sample as f64
            } else {
                span.orig_start_sample as f64
            };
        }
    }
    last.orig_end_sample as f64
}

/// Maps a segment `[start_sec, end_sec]` in packed chunk coordinates back to original 16 kHz
/// sample positions, snapping gap spillovers to their owning speech spans.
fn map_segment_to_orig(spans: &[SpanEntry], start_sec: f64, end_sec: f64) -> (f64, f64) {
    if spans.is_empty() {
        return (start_sec * SAMPLE_RATE, end_sec * SAMPLE_RATE);
    }
    let last_idx = spans.len() - 1;
    let mut start_s =
        (start_sec * SAMPLE_RATE).clamp(0.0, spans[last_idx].packed_end_sample as f64);
    let mut end_s =
        (end_sec * SAMPLE_RATE).clamp(start_s, spans[last_idx].packed_end_sample as f64);

    // Find the first span whose end lies after start_s.
    let mut k_start = spans
        .iter()
        .position(|sp| (sp.packed_end_sample as f64) > start_s)
        .unwrap_or(last_idx);
    if start_s < spans[k_start].packed_start_sample as f64 {
        if end_s <= spans[k_start].packed_start_sample as f64 && k_start > 0 {
            // Segment sits completely inside the silence gap before k_start.
            let boundary = spans[k_start - 1].orig_end_sample as f64;
            return (boundary, boundary);
        }
        start_s = spans[k_start].packed_start_sample as f64;
    }

    // Find the last span whose start lies before end_s.
    let mut k_end = spans
        .iter()
        .rposition(|sp| (sp.packed_start_sample as f64) < end_s)
        .unwrap_or(k_start)
        .max(k_start);
    if end_s > spans[k_end].packed_end_sample as f64 {
        end_s = spans[k_end].packed_end_sample as f64;
    }

    // Avoid stretching a segment across an excised long silence because of a tiny boundary sliver.
    if k_start < k_end {
        let lead_overlap = (spans[k_start].packed_end_sample as f64 - start_s).max(0.0);
        let tail_overlap = (end_s - spans[k_end].packed_start_sample as f64).max(0.0);
        if lead_overlap < SPAN_SLIVER_SAMPLES && tail_overlap > lead_overlap * 2.0 {
            k_start += 1;
            start_s = spans[k_start].packed_start_sample as f64;
        } else if tail_overlap < SPAN_SLIVER_SAMPLES && lead_overlap > tail_overlap * 2.0 {
            k_end -= 1;
            end_s = spans[k_end].packed_end_sample as f64;
        }
    }

    let s_span = &spans[k_start];
    let e_span = &spans[k_end];
    let orig_start = s_span.orig_start_sample as f64
        + (start_s - s_span.packed_start_sample as f64).clamp(0.0, s_span.len_samples() as f64);
    let orig_end = e_span.orig_start_sample as f64
        + (end_s - e_span.packed_start_sample as f64).clamp(0.0, e_span.len_samples() as f64);
    (orig_start, orig_end.max(orig_start))
}

/// Timeline of one chunk, or `None` when its timestamps are missing or severely invalid.
fn chunk_items(chunk: &ChunkIn) -> Option<Vec<Item>> {
    let segments: Vec<&Segment> = chunk
        .result
        .segments
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .collect();
    if segments.is_empty() {
        return chunk.result.text.trim().is_empty().then(Vec::new);
    }
    let spans = effective_spans(chunk);
    let packed_len_samples = spans.last()?.packed_end_sample;
    let packed_len_sec = packed_len_samples as f64 / SAMPLE_RATE;
    let orig_chunk_end_ms = ms_round(spans.last()?.orig_end_sample as f64 / SAMPLE_RATE * 1000.0);

    let mut items = Vec::with_capacity(segments.len());
    let mut previous_packed = 0.0f64;
    let mut previous_orig_start_ms = 0i64;

    for seg in segments {
        if !seg.start.is_finite() || !seg.end.is_finite() {
            return None;
        }
        if seg.start < -MAX_BACKWARD_OVERLAP_SECONDS {
            return None;
        }
        let mut clamped_start = seg.start;
        let mut start_corrected = false;
        if clamped_start < 0.0 {
            clamped_start = 0.0;
            start_corrected = true;
        }
        if clamped_start < previous_packed {
            if previous_packed - clamped_start > MAX_BACKWARD_OVERLAP_SECONDS + 1e-9 {
                return None;
            }
            clamped_start = previous_packed;
            start_corrected = true;
        }
        if seg.end < clamped_start - MAX_BACKWARD_OVERLAP_SECONDS - 1e-9 {
            return None;
        }
        let over = seg.end - packed_len_sec;
        if over > MAX_END_OVERSHOOT_SECONDS + 1e-9 {
            return None;
        }
        let clamped_end = if over > 0.0 {
            packed_len_sec
        } else {
            seg.end.max(clamped_start)
        };
        previous_packed = clamped_start;

        let (orig_start_samples, orig_end_samples) =
            map_segment_to_orig(&spans, clamped_start, clamped_end);
        let mut start_ms = ms_round(orig_start_samples / SAMPLE_RATE * 1000.0);
        let mut end_ms = ms_round(orig_end_samples / SAMPLE_RATE * 1000.0);
        if start_ms < previous_orig_start_ms {
            start_ms = previous_orig_start_ms;
            start_corrected = true;
        }

        let mut correction = if over > 0.0 {
            let raw_end_ms = orig_chunk_end_ms + ms_round(over * 1000.0);
            Some(Correction::ChunkEndGuard {
                original_end_ms: raw_end_ms,
                normalized_end_ms: end_ms,
            })
        } else if start_corrected {
            let raw_orig_start = map_point_to_orig(&spans, seg.start.max(0.0) * SAMPLE_RATE);
            let raw_start_ms = ms_round(raw_orig_start / SAMPLE_RATE * 1000.0);
            Some(Correction::MonotonicClamp {
                original_start_ms: raw_start_ms,
                normalized_start_ms: start_ms,
            })
        } else {
            None
        };

        if end_ms <= start_ms {
            if start_ms < orig_chunk_end_ms {
                let raw_end_ms = end_ms;
                end_ms = (start_ms + MIN_SEGMENT_MS).min(orig_chunk_end_ms);
                if correction.is_none() {
                    correction = Some(Correction::MinSpan {
                        original_end_ms: raw_end_ms,
                        normalized_end_ms: end_ms,
                    });
                }
            } else {
                // Skip degenerate zero-length trailing artifact instead of invalidating the timeline.
                continue;
            }
        }
        if end_ms <= start_ms {
            continue;
        }
        previous_orig_start_ms = start_ms;
        items.push(Item {
            start_ms,
            end_ms,
            text: seg.text.clone(),
            speaker: seg.speaker.clone(),
            chunk_index: chunk.index,
            correction,
        });
    }

    if items.is_empty() && !chunk.result.text.trim().is_empty() {
        return None;
    }
    Some(items)
}

/// Majority vote over chunk languages. Silent chunks or chunks with `None` do not veto the vote.
/// Returns `None` on an even tie with comparable text length.
fn resolve_language(chunks: &[ChunkIn]) -> Option<String> {
    struct Tally {
        canonical: String,
        chunks: usize,
        chars: usize,
    }
    let has_text_with_lang = chunks.iter().any(|c| {
        !c.result.text.trim().is_empty()
            && c.result
                .language
                .as_deref()
                .is_some_and(|l| !l.trim().is_empty())
    });

    let mut counts: HashMap<String, Tally> = HashMap::new();
    for chunk in chunks {
        let Some(raw) = chunk
            .result
            .language
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        else {
            continue;
        };
        let text_chars = chunk.result.text.trim().chars().count();
        if has_text_with_lang && text_chars == 0 {
            continue;
        }
        let key = raw.to_ascii_lowercase();
        let entry = counts.entry(key).or_insert_with(|| Tally {
            canonical: raw.to_owned(),
            chunks: 0,
            chars: 0,
        });
        entry.chunks += 1;
        entry.chars += text_chars;
    }

    let mut ranked: Vec<Tally> = counts.into_values().collect();
    if ranked.is_empty() {
        return None;
    }
    ranked.sort_by(|a, b| b.chunks.cmp(&a.chunks).then_with(|| b.chars.cmp(&a.chars)));
    if ranked.len() == 1 {
        return Some(ranked.remove(0).canonical);
    }
    let top = &ranked[0];
    let second = &ranked[1];
    if top.chunks > second.chunks || (top.chars >= second.chars.saturating_mul(2) && top.chars > 0)
    {
        Some(top.canonical.clone())
    } else {
        None
    }
}

/// Detects text rendered by `transcribe::diarize::render` (`[mm:ss] Speaker N\n...`).
fn is_stamped_diarized(stored: &Stored) -> bool {
    if stored.segments.is_empty() || !stored.segments.iter().any(|s| s.speaker.is_some()) {
        return false;
    }
    let text = stored.text.trim_start();
    let Some(rest) = text.strip_prefix('[') else {
        return false;
    };
    let Some((ts, after)) = rest.split_once("] ") else {
        return false;
    };
    !ts.is_empty()
        && ts.contains(':')
        && ts.bytes().all(|b| b.is_ascii_digit() || b == b':')
        && after.starts_with("Speaker ")
}

#[derive(Debug, Clone)]
struct Token {
    norm: String,
    byte_end: usize,
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF // Hiragana & Katakana
            | 0x3400..=0x4DBF // CJK Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0x20000..=0x2A6DF // CJK Extension B
    )
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    let mut word_end: usize = 0;
    let mut word_norm = String::new();

    let flush =
        |tokens: &mut Vec<Token>, in_word: &mut bool, word_end: usize, word_norm: &mut String| {
            if *in_word {
                *in_word = false;
                tokens.push(Token {
                    norm: std::mem::take(word_norm),
                    byte_end: word_end,
                });
            }
        };

    let mut in_word = false;
    while let Some((idx, ch)) = chars.next() {
        let next_end = idx + ch.len_utf8();
        if is_cjk(ch) {
            flush(&mut tokens, &mut in_word, word_end, &mut word_norm);
            tokens.push(Token {
                norm: ch.to_lowercase().to_string(),
                byte_end: next_end,
            });
        } else if ch.is_alphanumeric() {
            in_word = true;
            for lc in ch.to_lowercase() {
                word_norm.push(lc);
            }
            word_end = next_end;
        } else if ch == '\''
            && in_word
            && chars
                .peek()
                .is_some_and(|&(_, next)| next.is_alphanumeric())
        {
            word_norm.push('\'');
            word_end = next_end;
        } else {
            flush(&mut tokens, &mut in_word, word_end, &mut word_norm);
        }
    }
    flush(&mut tokens, &mut in_word, word_end, &mut word_norm);
    tokens
}

fn is_ascii_word_token(tok: &str) -> bool {
    !tok.is_empty() && !tok.chars().any(is_cjk)
}

/// True when `frag` is a strict prefix (at least 2 chars) of `full` (a clipped word at a cut).
fn is_clipped_word_prefix(frag: &str, full: &str) -> bool {
    is_ascii_word_token(frag)
        && is_ascii_word_token(full)
        && frag.chars().count() >= 2
        && full.len() > frag.len()
        && full.starts_with(frag)
}

/// True when `frag` is a strict suffix (at least 2 chars) of `full` (a clipped word at a cut).
fn is_clipped_word_suffix(frag: &str, full: &str) -> bool {
    is_ascii_word_token(frag)
        && is_ascii_word_token(full)
        && frag.chars().count() >= 2
        && full.len() > frag.len()
        && full.ends_with(frag)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OverlapAnchor {
    first_prev: usize,
    last_prev: usize,
    first_curr: usize,
    last_curr: usize,
}

/// Boundary-strict suffix-prefix overlap match between the tail of `prev` and the head of `curr`.
///
/// Requires an exact contiguous suffix-prefix match, allowing at most one clipped non-CJK word
/// fragment at the cut edge only when it is a verifiable prefix/suffix of the adjacent full word
/// on the opposite side. Unmatched unique words (such as negation tokens) are never discarded.
fn find_overlap_anchor(prev: &[&str], curr: &[&str]) -> Option<OverlapAnchor> {
    let m = prev.len();
    let n = curr.len();
    if m == 0 || n == 0 {
        return None;
    }

    let mut best: Option<((usize, usize), OverlapAnchor)> = None;

    for prev_tail_skip in 0..=1usize {
        if prev_tail_skip >= m {
            continue;
        }
        let p_end = m - prev_tail_skip;
        for curr_head_skip in 0..=1usize {
            if curr_head_skip >= n {
                continue;
            }
            let c_start = curr_head_skip;
            let max_k = p_end.min(n - c_start);

            for k in (1..=max_k).rev() {
                let first_prev = p_end - k;
                let last_prev = p_end - 1;
                let last_curr = c_start + k - 1;
                if prev[first_prev..p_end] != curr[c_start..c_start + k] {
                    continue;
                }
                if prev_tail_skip == 1 {
                    let Some(next_curr) = curr.get(last_curr + 1) else {
                        continue;
                    };
                    if !is_clipped_word_prefix(prev[m - 1], next_curr) {
                        continue;
                    }
                }
                if curr_head_skip == 1 {
                    if first_prev == 0 {
                        continue;
                    }
                    if !is_clipped_word_suffix(curr[0], prev[first_prev - 1]) {
                        continue;
                    }
                }
                if k == 1 {
                    let tok = prev[last_prev];
                    let strong_single = prev_tail_skip == 0
                        && curr_head_skip == 0
                        && is_ascii_word_token(tok)
                        && tok.chars().count() >= 5;
                    if !strong_single {
                        continue;
                    }
                }
                let exact_edges =
                    usize::from(prev_tail_skip == 0) + usize::from(curr_head_skip == 0);
                let rank = (k, exact_edges);
                let anchor = OverlapAnchor {
                    first_prev,
                    last_prev,
                    first_curr: c_start,
                    last_curr,
                };
                if best.is_none_or(|(best_rank, _)| rank > best_rank) {
                    best = Some((rank, anchor));
                }
                break;
            }
        }
    }

    best.map(|(_, anchor)| anchor)
}

/// Extracts a leading `"Speaker N:"` or `"Unknown speaker:"` label from a line.
fn parse_speaker_prefix(line: &str) -> Option<(&str, usize)> {
    if line.starts_with("Unknown speaker:") {
        let label = &line[.."Unknown speaker:".len()];
        return Some((label, label.len()));
    }
    let rest = line.strip_prefix("Speaker ")?;
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    if rest.as_bytes().get(digits_len) != Some(&b':') {
        return None;
    }
    let end = "Speaker ".len() + digits_len + 1;
    Some((&line[..end], end))
}

fn starts_with_closing_punctuation(s: &str) -> bool {
    s.chars().next().is_some_and(|c| {
        matches!(
            c,
            ',' | '.'
                | '?'
                | '!'
                | ';'
                | ':'
                | ')'
                | ']'
                | '，'
                | '。'
                | '？'
                | '！'
                | '、'
                | '；'
                | '：'
                | '）'
                | '】'
        )
    })
}

fn join_stitched(left: &str, right: &str) -> String {
    let left = left.trim_end();
    if left.is_empty() {
        return right.trim_start().to_owned();
    }
    if right.trim().is_empty() {
        return left.to_owned();
    }
    if right.starts_with('\n') {
        return format!("{left}{right}");
    }
    if starts_with_closing_punctuation(right) {
        return format!("{left}{right}");
    }
    let right = right.trim_start();
    let cjk_boundary =
        left.chars().last().is_some_and(is_cjk) && right.chars().next().is_some_and(is_cjk);
    if cjk_boundary {
        format!("{left}{right}")
    } else {
        format!("{left} {right}")
    }
}

/// Stitches two overlapping chunk texts using boundary-strict suffix-prefix deduplication without
/// inserting artificial paragraph breaks or dropping speaker labels.
fn stitch_overlap_text(prev: &str, curr: &str) -> String {
    let prev_last_line_start = prev.rfind('\n').map_or(0, |i| i + 1);
    let prev_last_line = &prev[prev_last_line_start..];
    let prev_speaker = parse_speaker_prefix(prev_last_line);

    let curr_first_line_end = curr.find('\n').unwrap_or(curr.len());
    let curr_first_line = &curr[..curr_first_line_end];
    let curr_speaker = parse_speaker_prefix(curr_first_line);

    if let Some((curr_lbl, curr_body_start)) = curr_speaker {
        if let Some((prev_lbl, prev_body_rel)) = prev_speaker
            && prev_lbl == curr_lbl
        {
            let prev_body_start = prev_last_line_start + prev_body_rel;
            let prev_body = &prev[prev_body_start..];
            let curr_body = &curr[curr_body_start..];

            let prev_tokens = tokenize(prev_body);
            let curr_tokens = tokenize(curr_body);
            let prev_offset = prev_tokens.len().saturating_sub(OVERLAP_TOKEN_WINDOW);
            let prev_slice = &prev_tokens[prev_offset..];
            let curr_slice = &curr_tokens[..curr_tokens.len().min(OVERLAP_TOKEN_WINDOW)];

            let prev_norms: Vec<&str> = prev_slice.iter().map(|t| t.norm.as_str()).collect();
            let curr_norms: Vec<&str> = curr_slice.iter().map(|t| t.norm.as_str()).collect();
            if let Some(anchor) = find_overlap_anchor(&prev_norms, &curr_norms) {
                let left = &prev[..prev_body_start + prev_slice[anchor.last_prev].byte_end];
                let right = &curr[curr_body_start + curr_slice[anchor.last_curr].byte_end..];
                return join_stitched(left, right);
            }
        }
        return format!("{}\n{}", prev.trim_end(), curr.trim_start());
    }

    let prev_tokens = tokenize(prev);
    let curr_tokens = tokenize(curr);
    let prev_offset = prev_tokens.len().saturating_sub(OVERLAP_TOKEN_WINDOW);
    let prev_slice = &prev_tokens[prev_offset..];
    let curr_slice = &curr_tokens[..curr_tokens.len().min(OVERLAP_TOKEN_WINDOW)];

    let prev_norms: Vec<&str> = prev_slice.iter().map(|t| t.norm.as_str()).collect();
    let curr_norms: Vec<&str> = curr_slice.iter().map(|t| t.norm.as_str()).collect();

    if let Some(anchor) = find_overlap_anchor(&prev_norms, &curr_norms) {
        let left = &prev[..prev_slice[anchor.last_prev].byte_end];
        let right = &curr[curr_slice[anchor.last_curr].byte_end..];
        join_stitched(left, right)
    } else {
        join_stitched(prev, curr)
    }
}

/// Deduplicates overlapping timeline segments across a monologue hard split using boundary-strict
/// suffix-prefix alignment only when candidate segments actually intersect in `[start_ms, end_ms]`.
/// Returns `true` when boundary items genuinely intersected in time, or `false` when they were
/// disjoint inside the overlap window and both must be preserved separately.
fn dedup_overlap_items(
    prev_items: &mut Vec<Item>,
    curr_items: &mut Vec<Item>,
    overlap_start_ms: i64,
    overlap_end_ms: i64,
) -> bool {
    if prev_items.is_empty() || curr_items.is_empty() || overlap_end_ms <= overlap_start_ms {
        return false;
    }
    let Some(prev_last_item) = prev_items.last() else {
        return false;
    };
    let Some(curr_first_item) = curr_items.first() else {
        return false;
    };
    // Require real `[start_ms, end_ms]` intersection between the adjacent boundary items, not
    // merely falling inside the same overlap window (e.g. 8.1-8.4 s and 9.6-9.9 s are disjoint).
    let in_window =
        prev_last_item.end_ms > overlap_start_ms && curr_first_item.start_ms < overlap_end_ms;
    let items_intersect = prev_last_item.end_ms > curr_first_item.start_ms
        && curr_first_item.end_ms > prev_last_item.start_ms;
    if !in_window || !items_intersect {
        return false;
    }

    let speakers_differ = match (
        prev_last_item.speaker.as_deref(),
        curr_first_item.speaker.as_deref(),
    ) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };

    if !speakers_differ {
        let window_start = overlap_start_ms - 500;
        let window_end = overlap_end_ms + 500;

        let mut prev_zone_start = prev_items
            .iter()
            .position(|it| it.end_ms >= window_start)
            .unwrap_or_else(|| prev_items.len().saturating_sub(1));
        if prev_zone_start == prev_items.len() {
            prev_zone_start = prev_items.len().saturating_sub(1);
        }
        let curr_zone_end = curr_items
            .iter()
            .rposition(|it| it.start_ms <= window_end)
            .map_or(1, |idx| (idx + 1).min(curr_items.len()));

        struct ItemTok {
            item_idx: usize,
            tok: Token,
        }
        let mut prev_toks: Vec<ItemTok> = Vec::new();
        for (idx, item) in prev_items.iter().enumerate().skip(prev_zone_start) {
            for tok in tokenize(&item.text) {
                prev_toks.push(ItemTok { item_idx: idx, tok });
            }
        }
        let mut curr_toks: Vec<ItemTok> = Vec::new();
        for (idx, item) in curr_items.iter().enumerate().take(curr_zone_end) {
            for tok in tokenize(&item.text) {
                curr_toks.push(ItemTok { item_idx: idx, tok });
            }
        }

        let prev_offset = prev_toks.len().saturating_sub(OVERLAP_TOKEN_WINDOW);
        let prev_slice = &prev_toks[prev_offset..];
        let curr_slice = &curr_toks[..curr_toks.len().min(OVERLAP_TOKEN_WINDOW)];
        let prev_norms: Vec<&str> = prev_slice.iter().map(|t| t.tok.norm.as_str()).collect();
        let curr_norms: Vec<&str> = curr_slice.iter().map(|t| t.tok.norm.as_str()).collect();

        if let Some(anchor) = find_overlap_anchor(&prev_norms, &curr_norms) {
            let prev_match_start = prev_items[prev_slice[anchor.first_prev].item_idx].start_ms;
            let prev_match_end = prev_items[prev_slice[anchor.last_prev].item_idx].end_ms;
            let curr_match_start = curr_items[curr_slice[anchor.first_curr].item_idx].start_ms;
            let curr_match_end = curr_items[curr_slice[anchor.last_curr].item_idx].end_ms;
            if prev_match_end > curr_match_start && curr_match_end > prev_match_start {
                let p_cut = &prev_slice[anchor.last_prev];
                let c_cut = &curr_slice[anchor.last_curr];

                // Keep prev_items through p_cut.item_idx, trimming its trailing text after the anchor.
                prev_items.truncate(p_cut.item_idx + 1);
                let prev_last = &mut prev_items[p_cut.item_idx];
                let orig_prev_len = prev_last.text.len().max(1);
                let kept_prev = prev_last.text[..p_cut.tok.byte_end].trim_end().to_owned();
                if kept_prev.is_empty() {
                    prev_items.pop();
                } else {
                    if p_cut.tok.byte_end < orig_prev_len {
                        let frac = p_cut.tok.byte_end as f64 / orig_prev_len as f64;
                        let span = (prev_last.end_ms - prev_last.start_ms) as f64;
                        let new_end =
                            prev_last.start_ms + ms_round(span * frac).max(MIN_SEGMENT_MS);
                        prev_last.end_ms = new_end.min(prev_last.end_ms);
                    }
                    prev_last.text = kept_prev;
                }

                // Drop curr_items before c_cut.item_idx and trim leading text through the anchor.
                let orig_curr_len = curr_items[c_cut.item_idx].text.len().max(1);
                let rest_curr = curr_items[c_cut.item_idx].text[c_cut.tok.byte_end..]
                    .trim_start()
                    .to_owned();
                let drop_count = if rest_curr.is_empty() {
                    c_cut.item_idx + 1
                } else {
                    let target = &mut curr_items[c_cut.item_idx];
                    if c_cut.tok.byte_end > 0 {
                        let frac = c_cut.tok.byte_end as f64 / orig_curr_len as f64;
                        let span = (target.end_ms - target.start_ms) as f64;
                        let new_start = target.start_ms + ms_round(span * frac);
                        target.start_ms =
                            new_start.min(target.end_ms.saturating_sub(MIN_SEGMENT_MS));
                    }
                    target.text = rest_curr;
                    c_cut.item_idx
                };
                curr_items.drain(..drop_count);
            }
        }
    }

    // Keep boundary timestamps monotonic across the stitch without deleting unique text.
    if let (Some(prev_last), Some(curr_first)) = (prev_items.last_mut(), curr_items.first_mut())
        && curr_first.start_ms < prev_last.end_ms
    {
        let mid = (prev_last.end_ms + curr_first.start_ms) / 2;
        let clamped = mid
            .max(prev_last.start_ms + MIN_SEGMENT_MS)
            .min(curr_first.end_ms.saturating_sub(MIN_SEGMENT_MS));
        if clamped > prev_last.start_ms && clamped < curr_first.end_ms {
            prev_last.end_ms = clamped;
            curr_first.start_ms = clamped;
        } else {
            curr_first.start_ms = curr_first.start_ms.max(prev_last.start_ms);
            if curr_first.end_ms <= curr_first.start_ms {
                curr_first.end_ms = curr_first.start_ms + MIN_SEGMENT_MS;
            }
        }
    }
    true
}

/// Renders transcript text directly from the deduplicated timeline items so timed prose and
/// timeline entries always stay consistent across overlap boundaries.
fn render_timed_text(
    items: &[Item],
    inline_chunks: &HashSet<usize>,
    use_speaker_lines: bool,
) -> String {
    if use_speaker_lines {
        let mut out = String::new();
        let mut prev_chunk: Option<usize> = None;
        let mut prev_speaker: Option<&str> = None;
        for item in items {
            let body = item.text.trim();
            if body.is_empty() {
                continue;
            }
            let speaker = item.speaker.as_deref().unwrap_or("Speaker");
            if prev_chunk.is_none() {
                out.push_str(&format!("{speaker}: {body}"));
            } else if prev_chunk == Some(item.chunk_index)
                || inline_chunks.contains(&item.chunk_index)
            {
                if prev_speaker == Some(speaker) {
                    out = join_stitched(&out, body);
                } else {
                    out.push('\n');
                    out.push_str(&format!("{speaker}: {body}"));
                }
            } else {
                out.push_str("\n\n");
                out.push_str(&format!("{speaker}: {body}"));
            }
            prev_chunk = Some(item.chunk_index);
            prev_speaker = Some(speaker);
        }
        return out;
    }

    let mut out = String::new();
    let mut idx = 0usize;
    while idx < items.len() {
        let chunk_idx = items[idx].chunk_index;
        let mut chunk_text = String::new();
        while idx < items.len() && items[idx].chunk_index == chunk_idx {
            let body = items[idx].text.trim();
            if !body.is_empty() {
                chunk_text = join_stitched(&chunk_text, body);
            }
            idx += 1;
        }
        if chunk_text.is_empty() {
            continue;
        }
        if out.is_empty() {
            out = chunk_text;
        } else if inline_chunks.contains(&chunk_idx) {
            out = join_stitched(&out, &chunk_text);
        } else {
            out.push_str("\n\n");
            out.push_str(&chunk_text);
        }
    }
    out
}

/// Renders merged diarized items with their real mapped recording timestamps, grouped by chunk so
/// chunk-local speaker numbering stays clear across parts.
fn render_diarized_timeline(items: &[Item]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut part_num = 0usize;
    let mut idx = 0usize;
    while idx < items.len() {
        let chunk_idx = items[idx].chunk_index;
        let start = idx;
        while idx < items.len() && items[idx].chunk_index == chunk_idx {
            idx += 1;
        }
        let segs: Vec<Segment> = items[start..idx]
            .iter()
            .map(|it| Segment {
                start: it.start_ms as f64 / 1000.0,
                end: it.end_ms as f64 / 1000.0,
                text: it.text.trim().to_owned(),
                speaker: it.speaker.clone(),
            })
            .filter(|s| !s.text.is_empty())
            .collect();
        if !segs.is_empty() {
            part_num += 1;
            let rendered = diarize::render(&segs, part_num);
            if !rendered.is_empty() {
                parts.push(rendered);
            }
        }
    }
    parts.join("\n\n")
}

pub fn merge(chunks: &[ChunkIn]) -> Merged {
    let mut text = String::new();
    let mut prev_text_end_sample: Option<u64> = None;
    for chunk in chunks {
        let piece = chunk.result.text.trim();
        if piece.is_empty() {
            continue;
        }
        let genuine_overlap = chunk.overlap_prefix_samples > 0
            && prev_text_end_sample.is_some_and(|prev_end| prev_end > chunk.start_sample);
        if text.is_empty() {
            text.push_str(piece);
        } else if genuine_overlap {
            text = stitch_overlap_text(&text, piece);
        } else {
            text.push_str("\n\n");
            text.push_str(piece);
        }
        prev_text_end_sample = Some(chunk.end_sample);
    }
    let language = resolve_language(chunks);

    let mut items: Vec<Item> = Vec::new();
    let mut untimed: Vec<usize> = Vec::new();
    let mut prev_chunk_end_sample: Option<u64> = None;
    let mut inline_chunks: HashSet<usize> = HashSet::new();
    let has_overlap_chunks = chunks.iter().any(|c| c.overlap_prefix_samples > 0);
    for (pos, chunk) in chunks.iter().enumerate() {
        match chunk_items(chunk) {
            Some(mut found) => {
                if chunk.overlap_prefix_samples > 0
                    && let Some(prev_end) = prev_chunk_end_sample
                    && prev_end > chunk.start_sample
                    && !items.is_empty()
                    && !found.is_empty()
                {
                    let overlap_end_sample =
                        prev_end.min(chunk.start_sample + chunk.overlap_prefix_samples);
                    let overlap_start_ms =
                        ms_round(chunk.start_sample as f64 / SAMPLE_RATE * 1000.0);
                    let overlap_end_ms = ms_round(overlap_end_sample as f64 / SAMPLE_RATE * 1000.0);
                    if dedup_overlap_items(&mut items, &mut found, overlap_start_ms, overlap_end_ms)
                    {
                        inline_chunks.insert(chunk.index);
                    }
                }
                items.append(&mut found);
            }
            None => untimed.push(pos),
        }
        prev_chunk_end_sample = Some(chunk.end_sample);
    }
    let gaps: Vec<Value> = untimed
        .iter()
        .filter_map(|&pos| {
            let chunk = &chunks[pos];
            let piece = chunk.result.text.trim();
            if piece.is_empty() {
                return None;
            }
            Some(json!({
                "start_ms": ms_round(chunk.start_sample as f64 / SAMPLE_RATE * 1000.0),
                "end_ms": ms_round(chunk.end_sample as f64 / SAMPLE_RATE * 1000.0),
                "text": piece,
                "chunk_index": chunk.index,
                "timestamp_source": "missing",
            }))
        })
        .collect();
    let needs_alignment = !untimed.is_empty();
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

    if gaps.is_empty() {
        if !items.is_empty() && chunks.iter().any(|c| is_stamped_diarized(c.result)) {
            let rendered = render_diarized_timeline(&items);
            if !rendered.is_empty() {
                text = rendered;
            }
        } else if !items.is_empty() && has_overlap_chunks {
            let use_speaker_lines = chunks.iter().any(|c| {
                c.result
                    .text
                    .lines()
                    .next()
                    .is_some_and(|line| parse_speaker_prefix(line.trim()).is_some())
            });
            let rendered = render_timed_text(&items, &inline_chunks, use_speaker_lines);
            if !rendered.is_empty() {
                text = rendered;
            }
        }
    }

    let normalized = items.iter().any(|i| i.correction.is_some());
    let multi_chunk = chunks.len() > 1;
    let timestamp_source = if items.is_empty() {
        None
    } else if !gaps.is_empty() {
        Some("partial")
    } else if normalized {
        Some("normalized")
    } else {
        Some("native")
    };
    let mut timeline: Vec<Value> = items
        .iter()
        .map(|i| {
            let source = if i.correction.is_some() {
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
                if multi_chunk {
                    v["speaker_scope"] = json!("chunk");
                }
            }
            if let Some(corr) = i.correction {
                v["timestamp_correction"] = match corr {
                    Correction::ChunkEndGuard {
                        original_end_ms,
                        normalized_end_ms,
                    } => json!({
                        "reason": "chunk_end_guard",
                        "original_end_ms": original_end_ms,
                        "normalized_end_ms": normalized_end_ms,
                        "chunk_index": i.chunk_index,
                    }),
                    Correction::MonotonicClamp {
                        original_start_ms,
                        normalized_start_ms,
                    } => json!({
                        "reason": "monotonic_clamp",
                        "original_start_ms": original_start_ms,
                        "normalized_start_ms": normalized_start_ms,
                        "chunk_index": i.chunk_index,
                    }),
                    Correction::MinSpan {
                        original_end_ms,
                        normalized_end_ms,
                    } => json!({
                        "reason": "min_span",
                        "original_end_ms": original_end_ms,
                        "normalized_end_ms": normalized_end_ms,
                        "chunk_index": i.chunk_index,
                    }),
                };
            }
            v
        })
        .collect();
    if !gaps.is_empty() {
        timeline.extend(gaps);
        timeline.sort_by_key(|row| (row["start_ms"].as_i64(), row["end_ms"].as_i64()));
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::plan::{
        ChunkLimits, DEFAULT_OVERLAP_SAMPLES, SAMPLE_RATE as SR, plan_chunks,
    };

    fn seg(start: f64, end: f64, text: &str) -> Segment {
        Segment {
            start,
            end,
            text: text.into(),
            speaker: None,
        }
    }

    fn speaker_seg(start: f64, end: f64, text: &str, speaker: &str) -> Segment {
        Segment {
            start,
            end,
            text: text.into(),
            speaker: Some(speaker.into()),
        }
    }

    fn stored(text: &str, language: Option<&str>, segments: Vec<Segment>) -> Stored {
        Stored {
            text: text.into(),
            language: language.map(Into::into),
            segments,
        }
    }

    fn chunk<'a>(
        index: usize,
        start_sample: u64,
        end_sample: u64,
        result: &'a Stored,
    ) -> ChunkIn<'a> {
        ChunkIn {
            index,
            start_sample,
            end_sample,
            spans: &[],
            overlap_prefix_samples: 0,
            result,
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
        let m = merge(&[chunk(0, 0, 160_000, &a), chunk(1, 160_000, 240_000, &b)]);
        assert!(!m.needs_alignment);
        assert_eq!(m.transcript.text, "one\n\ntwo");
        assert_eq!(m.transcript.language.as_deref(), Some("en"));
        assert_eq!(m.timestamp_source, Some("native"));
        assert_eq!(m.timeline[1]["start_ms"], 10_500);
        assert_eq!(m.timeline[1]["end_ms"], 11_000);
    }

    #[test]
    fn overshoot_up_to_one_second_is_normalized_and_larger_needs_alignment() {
        for overshoot in [0.04, 0.06, 0.50, 0.99] {
            let ok = stored("x", None, vec![seg(0.0, 10.0 + overshoot, "x")]);
            let m = merge(&[chunk(0, 0, 160_000, &ok)]);
            assert!(
                !m.needs_alignment,
                "overshoot {overshoot}s should clamp without clearing the timeline"
            );
            assert_eq!(m.timeline[0]["end_ms"], 10_000);
            assert_eq!(
                m.timeline[0]["timestamp_correction"]["original_end_ms"],
                ms_round((10.0 + overshoot) * 1000.0)
            );
            assert_eq!(m.timestamp_source, Some("normalized"));
        }

        let severe = stored("x", None, vec![seg(0.0, 11.5, "x")]);
        let m = merge(&[chunk(0, 0, 160_000, &severe)]);
        assert!(m.needs_alignment);
        assert!(m.timeline.is_empty());
    }

    #[test]
    fn minor_backward_overlap_and_zero_duration_clamp_safely() {
        let s = stored(
            "hello world bye",
            Some("en"),
            vec![
                seg(1.0, 2.5, "hello"),
                seg(2.2, 3.5, "world"), // 0.3 s backward overlap from 2.5? Wait: 2.2 >= 1.0, next is backward:
                seg(2.0, 4.0, "backstep"), // 0.2 s backward from previous start 2.2 (< 0.5 s)
                seg(4.0, 4.0, "zero"),  // zero-length segment with room left
                seg(10.0, 10.0, "tail-zero"), // zero-length right at chunk end -> skipped
            ],
        );
        let m = merge(&[chunk(0, 0, 160_000, &s)]);
        assert!(!m.needs_alignment);
        assert_eq!(m.timestamp_source, Some("normalized"));
        assert_eq!(m.timeline.len(), 4);
        for w in m.timeline.windows(2) {
            assert!(w[1]["start_ms"].as_i64().unwrap() >= w[0]["start_ms"].as_i64().unwrap());
        }
        assert!(
            m.timeline
                .iter()
                .all(|it| it["end_ms"].as_i64().unwrap() > it["start_ms"].as_i64().unwrap())
        );
    }

    #[test]
    fn text_without_timings_needs_alignment_and_even_language_ties_drop() {
        let a = stored("hello", Some("en"), vec![]);
        let b = stored("hallo", Some("de"), vec![seg(0.0, 1.0, "hallo")]);
        let m = merge(&[chunk(0, 0, 16_000, &b), chunk(1, 16_000, 32_000, &a)]);
        assert!(m.needs_alignment);
        assert_eq!(m.transcript.language, None);
        assert_eq!(m.timestamp_source, Some("partial"));
        assert_eq!(m.timeline.len(), 2);
        assert_eq!(m.timeline[0]["timestamp_source"], "native");
        assert_eq!(m.timeline[0]["text"], "hallo");
        assert_eq!(m.timeline[1]["timestamp_source"], "missing");
        assert_eq!(m.timeline[1]["text"], "hello");
    }

    #[test]
    fn language_majority_vote_survives_silent_or_missing_chunks() {
        let silent = stored("", None, vec![]);
        let en = stored(
            "hello world",
            Some("en"),
            vec![seg(0.0, 1.0, "hello world")],
        );
        let de = stored("ja", Some("de"), vec![seg(0.0, 0.5, "ja")]);
        let chunks = vec![
            chunk(0, 0, 16_000, &en),
            chunk(1, 16_000, 32_000, &silent),
            chunk(2, 32_000, 48_000, &en),
            chunk(3, 48_000, 64_000, &de),
        ];
        let m = merge(&chunks);
        assert_eq!(m.transcript.language.as_deref(), Some("en"));
    }

    #[test]
    fn virtual_timeline_round_trip_on_ten_hour_packed_recording() {
        let total_samples = 36_000 * SR;
        let orig_spans: Vec<(u64, u64)> = (0..600u64)
            .map(|i| {
                let dur_secs = 5 + (i % 11);
                let start = i * 60 * SR;
                (start, start + dur_secs * SR)
            })
            .collect();
        let limits = ChunkLimits::from_seconds(300, 720);
        let planned = plan_chunks(&orig_spans, &[], total_samples, limits);
        assert!(planned.len() <= 25);

        // Simulate provider returning one segment per packed span inside each packed chunk.
        let mut expected_times: Vec<(i64, i64)> = Vec::new();
        let stored_results: Vec<Stored> = planned
            .iter()
            .map(|c| {
                let mut segs = Vec::with_capacity(c.spans.len());
                let mut texts = Vec::with_capacity(c.spans.len());
                for (si, sp) in c.spans.iter().enumerate() {
                    let s_sec = sp.packed_start_sample as f64 / SAMPLE_RATE + 0.2;
                    let e_sec = sp.packed_end_sample as f64 / SAMPLE_RATE - 0.2;
                    let expected_s =
                        ms_round((sp.orig_start_sample as f64 / SAMPLE_RATE + 0.2) * 1000.0);
                    let expected_e =
                        ms_round((sp.orig_end_sample as f64 / SAMPLE_RATE - 0.2) * 1000.0);
                    expected_times.push((expected_s, expected_e));
                    let label = format!("utterance {si}");
                    texts.push(label.clone());
                    segs.push(seg(s_sec, e_sec, &label));
                }
                stored(&texts.join(" "), Some("en"), segs)
            })
            .collect();

        let chunk_ins: Vec<ChunkIn> = planned
            .iter()
            .zip(&stored_results)
            .enumerate()
            .map(|(index, (p, r))| ChunkIn {
                index,
                start_sample: p.start_sample,
                end_sample: p.end_sample,
                spans: &p.spans,
                overlap_prefix_samples: p.overlap_prefix_samples,
                result: r,
            })
            .collect();

        let m = merge(&chunk_ins);
        assert!(!m.needs_alignment);
        assert_eq!(m.timeline.len(), expected_times.len());
        let mut prev_start = -1i64;
        for (item, (exp_s, exp_e)) in m.timeline.iter().zip(expected_times) {
            let got_s = item["start_ms"].as_i64().unwrap();
            let got_e = item["end_ms"].as_i64().unwrap();
            assert!(got_s >= prev_start, "timeline must be monotonic");
            assert!(
                (got_s - exp_s).abs() < 50,
                "start drift {}ms exceeded 50ms",
                (got_s - exp_s).abs()
            );
            assert!(
                (got_e - exp_e).abs() < 50,
                "end drift {}ms exceeded 50ms",
                (got_e - exp_e).abs()
            );
            prev_start = got_s;
        }
    }

    #[test]
    fn monologue_overlap_deduplicates_with_lcs_and_avoids_blank_line_break() {
        // Chunk 0: 0..10 s. Chunk 1: 8..18 s (2 s overlap).
        let c0 = stored(
            "Hello team we decided to ship the feature tomorr",
            Some("en"),
            vec![
                seg(0.0, 5.0, "Hello team"),
                seg(5.0, 10.0, "we decided to ship the feature tomorr"),
            ],
        );
        let c1 = stored(
            "cided to ship the feature tomorrow morning and celebrate",
            Some("en"),
            vec![
                seg(0.0, 4.0, "cided to ship the feature tomorrow morning"),
                seg(4.0, 8.0, "and celebrate"),
            ],
        );
        let m = merge(&[
            ChunkIn {
                index: 0,
                start_sample: 0,
                end_sample: 10 * SR,
                spans: &[],
                overlap_prefix_samples: 0,
                result: &c0,
            },
            ChunkIn {
                index: 1,
                start_sample: 8 * SR,
                end_sample: 18 * SR,
                spans: &[],
                overlap_prefix_samples: DEFAULT_OVERLAP_SAMPLES,
                result: &c1,
            },
        ]);
        assert!(!m.needs_alignment);
        assert_eq!(
            m.transcript.text,
            "Hello team we decided to ship the feature tomorrow morning and celebrate"
        );
        assert!(!m.transcript.text.contains("\n\n"));
        let joined_timeline: String = m
            .timeline
            .iter()
            .map(|it| it["text"].as_str().unwrap().trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            joined_timeline,
            "Hello team we decided to ship the feature tomorrow morning and celebrate"
        );
        for w in m.timeline.windows(2) {
            assert!(w[1]["start_ms"].as_i64().unwrap() >= w[0]["start_ms"].as_i64().unwrap());
        }
    }

    #[test]
    fn cjk_overlap_deduplicates_without_inserting_spaces() {
        let merged =
            stitch_overlap_text("我们决定明天上线这个新功", "天上线这个新功能并且通知大家");
        assert_eq!(merged, "我们决定明天上线这个新功能并且通知大家");
    }

    #[test]
    fn diarized_chunks_render_real_mapped_timestamps_instead_of_resetting_to_zero() {
        let c0 = stored(
            "[00:00] Speaker 1\nMorning everyone.",
            None,
            vec![speaker_seg(0.0, 4.0, "Morning everyone.", "Speaker 1")],
        );
        let c1 = stored(
            "[00:00] Speaker 1\nLet us review the numbers.",
            None,
            vec![speaker_seg(
                2.0,
                6.0,
                "Let us review the numbers.",
                "Speaker 1",
            )],
        );
        // Chunk 1 starts at 15:00 (900 s), so its first turn starts at 15:02.
        let m = merge(&[chunk(0, 0, 60 * SR, &c0), chunk(1, 900 * SR, 960 * SR, &c1)]);
        assert!(!m.needs_alignment);
        assert_eq!(
            m.transcript.text,
            "[00:00] Speaker 1\nMorning everyone.\n\n[15:02] Speaker 1 · Part 2\nLet us review the numbers."
        );
    }

    #[test]
    fn overlap_dedup_never_drops_unmatched_negation_words() {
        let cjk = stitch_overlap_text("今天可以不", "今天可以付款");
        assert!(
            cjk.contains('不'),
            "negation character must never be dropped: {cjk}"
        );
        assert!(
            cjk.contains("付款"),
            "second chunk tail must remain intact: {cjk}"
        );

        let en = stitch_overlap_text("we can not", "we can pay");
        assert!(
            en.contains("not"),
            "English negation word must never be dropped: {en}"
        );
        assert!(en.contains("pay"), "second chunk must remain intact: {en}");

        // Also check timeline dedup preserves both segments when text diverges across overlap.
        let c0 = stored("今天可以不", Some("zh"), vec![seg(0.0, 10.0, "今天可以不")]);
        let c1 = stored(
            "今天可以付款",
            Some("zh"),
            vec![seg(0.0, 8.0, "今天可以付款")],
        );
        let m = merge(&[
            ChunkIn {
                index: 0,
                start_sample: 0,
                end_sample: 10 * SR,
                spans: &[],
                overlap_prefix_samples: 0,
                result: &c0,
            },
            ChunkIn {
                index: 1,
                start_sample: 8 * SR,
                end_sample: 18 * SR,
                spans: &[],
                overlap_prefix_samples: DEFAULT_OVERLAP_SAMPLES,
                result: &c1,
            },
        ]);
        assert!(m.transcript.text.contains('不'));
        assert_eq!(m.timeline.len(), 2);
        assert!(m.timeline[0]["text"].as_str().unwrap().contains('不'));
        assert!(m.timeline[1]["text"].as_str().unwrap().contains("付款"));
    }

    #[test]
    fn repeated_phrases_across_silence_are_never_merged() {
        let c0 = stored("确认", Some("zh"), vec![seg(0.0, 1.0, "确认")]);
        let c1 = stored("确认", Some("zh"), vec![seg(0.0, 1.0, "确认")]);
        // Non-overlapping chunks separated by 60 seconds of silence.
        let m = merge(&[chunk(0, 0, 5 * SR, &c0), chunk(1, 65 * SR, 70 * SR, &c1)]);
        assert_eq!(m.transcript.text, "确认\n\n确认");
        assert_eq!(m.timeline.len(), 2);

        // Even if a caller erroneously sets overlap_prefix_samples on disjoint sample ranges,
        // lack of real sample intersection must keep both phrases separate.
        let m_disjoint = merge(&[
            ChunkIn {
                index: 0,
                start_sample: 0,
                end_sample: 5 * SR,
                spans: &[],
                overlap_prefix_samples: 0,
                result: &c0,
            },
            ChunkIn {
                index: 1,
                start_sample: 65 * SR,
                end_sample: 70 * SR,
                spans: &[],
                overlap_prefix_samples: DEFAULT_OVERLAP_SAMPLES,
                result: &c1,
            },
        ]);
        assert_eq!(m_disjoint.transcript.text, "确认\n\n确认");
        assert_eq!(m_disjoint.timeline.len(), 2);
    }

    #[test]
    fn mixed_cjk_english_and_speaker_labeled_overlaps_stitch_safely() {
        let mixed = stitch_overlap_text(
            "我们下周用 Rust 重构 audio pipe",
            "Rust 重构 audio pipeline 的核心模块",
        );
        assert_eq!(mixed, "我们下周用 Rust 重构 audio pipeline 的核心模块");

        // Same speaker across overlap deduplicates body while keeping speaker label intact.
        let same_speaker = stitch_overlap_text(
            "Speaker 1: We decided to ship the feature",
            "Speaker 1: to ship the feature tomorrow\nSpeaker 2: Sounds good",
        );
        assert_eq!(
            same_speaker,
            "Speaker 1: We decided to ship the feature tomorrow\nSpeaker 2: Sounds good"
        );

        // Different speakers never drop the incoming speaker label.
        let diff_speaker = stitch_overlap_text("Speaker 1: 确认。", "Speaker 2: 确认，明天开始。");
        assert_eq!(
            diff_speaker,
            "Speaker 1: 确认。\nSpeaker 2: 确认，明天开始。"
        );
    }

    #[test]
    fn disjoint_utterances_inside_overlap_window_are_both_preserved_in_text_and_timeline() {
        // Chunk 0 covers 0..10 s; chunk 1 covers 8..18 s (2 s overlap window = 8..10 s).
        // "确认" at 8.1..8.4 s and "确认" at 9.6..9.9 s do not intersect in time, so both
        // timeline and transcript text must preserve both utterances.
        let c0 = stored("确认", Some("zh"), vec![seg(8.1, 8.4, "确认")]);
        let c1 = stored("确认", Some("zh"), vec![seg(1.6, 1.9, "确认")]);
        let m = merge(&[
            ChunkIn {
                index: 0,
                start_sample: 0,
                end_sample: 10 * SR,
                spans: &[],
                overlap_prefix_samples: 0,
                result: &c0,
            },
            ChunkIn {
                index: 1,
                start_sample: 8 * SR,
                end_sample: 18 * SR,
                spans: &[],
                overlap_prefix_samples: DEFAULT_OVERLAP_SAMPLES,
                result: &c1,
            },
        ]);
        assert!(!m.needs_alignment);
        assert_eq!(m.timeline.len(), 2);
        assert_eq!(m.timeline[0]["start_ms"], 8_100);
        assert_eq!(m.timeline[0]["end_ms"], 8_400);
        assert_eq!(m.timeline[0]["text"], "确认");
        assert_eq!(m.timeline[1]["start_ms"], 9_600);
        assert_eq!(m.timeline[1]["end_ms"], 9_900);
        assert_eq!(m.timeline[1]["text"], "确认");
        assert_eq!(
            m.transcript.text, "确认\n\n确认",
            "timed transcript text and timeline must agree and keep both disjoint utterances"
        );
    }
}
