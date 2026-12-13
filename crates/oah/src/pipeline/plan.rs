//! Speech spans from VAD probabilities, bin-packed chunk planning, and virtual timeline maps
//! (spec/audio-pipeline.md sections 8 and 9). All positions are 16 kHz sample indexes.

use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: u64 = 16_000;
const FRAME: u64 = 512;
/// Speech spans closer than this (1.5 s) belong to one contiguous speech run.
const GAP: u64 = 24_000;
/// Timestamp guard (50 ms) added after the last span of a run.
const GUARD: u64 = 800;
/// Minimum inter-span pause (250 ms) treated as a clean cut boundary without overlap.
const MIN_PAUSE_CUT_GAP: u64 = 4_000;

/// Default silence buffer (400 ms) inserted between non-adjacent runs packed into one chunk.
pub const DEFAULT_INTER_SPAN_GAP: u64 = 6_400;
/// Default overlap (2.0 s) preserved across hard monologue splits.
pub const DEFAULT_OVERLAP_SAMPLES: u64 = 32_000;
/// Default packed speech target (600 s).
pub const DEFAULT_TARGET_SAMPLES: u64 = 600 * SAMPLE_RATE;
/// Default hard packed speech ceiling (720 s).
pub const DEFAULT_MAX_SAMPLES: u64 = 720 * SAMPLE_RATE;

// Byte thresholds from round(p * 255), and frame counts (32 ms per frame).
const THRESHOLD: u8 = 128;
const NEG_THRESHOLD: u8 = 89;
/// Minimum active speech length: 8 frames (256 ms), filtering sub-250 ms transient noise.
const MIN_SPEECH_FRAMES: usize = 8;
const MIN_SILENCE_FRAMES: usize = 13;
const PAD: u64 = 4_000; // 250 ms

/// Packing and splitting parameters for one chunk plan, all in 16 kHz samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLimits {
    pub target_samples: u64,
    pub max_samples: u64,
    pub inter_span_gap_samples: u64,
    pub overlap_samples: u64,
}

impl Default for ChunkLimits {
    fn default() -> Self {
        Self::from_seconds(
            DEFAULT_TARGET_SAMPLES / SAMPLE_RATE,
            DEFAULT_MAX_SAMPLES / SAMPLE_RATE,
        )
    }
}

impl ChunkLimits {
    pub fn from_seconds(target_secs: u64, max_secs: u64) -> Self {
        let max_samples = max_secs.max(10) * SAMPLE_RATE;
        let target_samples = (target_secs.max(5) * SAMPLE_RATE).min(max_samples);
        let overlap_samples = DEFAULT_OVERLAP_SAMPLES.min(max_samples / 4);
        let inter_span_gap_samples = DEFAULT_INTER_SPAN_GAP.min(max_samples / 10);
        Self {
            target_samples,
            max_samples,
            inter_span_gap_samples,
            overlap_samples,
        }
    }
}

/// Maps one contiguous slice inside a packed chunk back to its exact sample range in the
/// original 16 kHz decoded audio.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpanEntry {
    pub packed_start_sample: u64,
    pub packed_end_sample: u64,
    pub orig_start_sample: u64,
    pub orig_end_sample: u64,
}

impl SpanEntry {
    pub fn len_samples(&self) -> u64 {
        self.packed_end_sample
            .saturating_sub(self.packed_start_sample)
    }

    pub fn is_valid(&self) -> bool {
        self.packed_end_sample > self.packed_start_sample
            && self.orig_end_sample > self.orig_start_sample
            && (self.packed_end_sample - self.packed_start_sample)
                == (self.orig_end_sample - self.orig_start_sample)
    }
}

/// One packed chunk ready to materialize from decoded PCM and send to the provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlannedChunk {
    /// Original start sample of the first span in this chunk.
    pub start_sample: u64,
    /// Original end sample of the last span in this chunk.
    pub end_sample: u64,
    /// Total length of the packed audio sent to the provider, in 16 kHz samples.
    pub packed_samples: u64,
    /// Ordered, non-overlapping spans mapping packed audio back to original audio.
    pub spans: Vec<SpanEntry>,
    /// Leading samples shared with the immediately preceding chunk on a hard monologue split.
    #[serde(default)]
    pub overlap_prefix_samples: u64,
}

impl PlannedChunk {
    /// A single contiguous chunk with an identity span map.
    pub fn contiguous(start_sample: u64, end_sample: u64) -> Self {
        let len = end_sample.saturating_sub(start_sample);
        Self {
            start_sample,
            end_sample,
            packed_samples: len,
            spans: if len > 0 {
                vec![SpanEntry {
                    packed_start_sample: 0,
                    packed_end_sample: len,
                    orig_start_sample: start_sample,
                    orig_end_sample: end_sample,
                }]
            } else {
                Vec::new()
            },
            overlap_prefix_samples: 0,
        }
    }

    /// Checks structural invariants after loading a persisted plan from disk.
    pub fn is_valid(&self, total_samples: u64) -> bool {
        if self.spans.is_empty() || self.packed_samples == 0 {
            return false;
        }
        let first = &self.spans[0];
        let last = &self.spans[self.spans.len() - 1];
        if first.packed_start_sample != 0
            || last.packed_end_sample != self.packed_samples
            || first.orig_start_sample != self.start_sample
            || last.orig_end_sample != self.end_sample
            || self.end_sample > total_samples
            || self.overlap_prefix_samples > first.len_samples()
        {
            return false;
        }
        for (i, span) in self.spans.iter().enumerate() {
            if !span.is_valid() {
                return false;
            }
            if i > 0 {
                let prev = &self.spans[i - 1];
                if span.packed_start_sample < prev.packed_end_sample
                    || span.orig_start_sample < prev.orig_end_sample
                {
                    return false;
                }
            }
        }
        true
    }
}

/// Speech spans `(start, end)` in samples, from per-frame probabilities.
pub fn speech_spans(probs: &[u8], total_samples: u64) -> Vec<(u64, u64)> {
    let mut raw: Vec<(usize, usize)> = Vec::new();
    let mut triggered = false;
    let mut start = 0usize;
    let mut temp_end: Option<usize> = None;
    for (i, &v) in probs.iter().enumerate() {
        if v >= THRESHOLD {
            if !triggered {
                triggered = true;
                start = i;
            }
            temp_end = None;
        } else if triggered {
            if v < NEG_THRESHOLD {
                let te = *temp_end.get_or_insert(i);
                if i - te >= MIN_SILENCE_FRAMES {
                    if te - start >= MIN_SPEECH_FRAMES {
                        raw.push((start, te));
                    }
                    triggered = false;
                    temp_end = None;
                }
            } else {
                // Frame falls inside the hysteresis band [NEG_THRESHOLD, THRESHOLD): speech
                // continues, so cancel any pending silence countdown.
                temp_end = None;
            }
        }
    }
    if triggered {
        let end = temp_end.unwrap_or(probs.len());
        if end - start >= MIN_SPEECH_FRAMES {
            raw.push((start, end));
        }
    }

    let mut out: Vec<(u64, u64)> = Vec::new();
    for (f0, f1) in raw {
        let s = (f0 as u64 * FRAME).saturating_sub(PAD);
        let e = (f1 as u64 * FRAME + PAD).min(total_samples);
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out.retain(|(s, e)| e > s);
    out
}

struct ChunkBuilder {
    spans: Vec<SpanEntry>,
    packed_samples: u64,
    overlap_prefix_samples: u64,
}

impl ChunkBuilder {
    fn single(orig_start: u64, orig_end: u64, overlap_prefix_samples: u64) -> Self {
        let len = orig_end - orig_start;
        Self {
            spans: vec![SpanEntry {
                packed_start_sample: 0,
                packed_end_sample: len,
                orig_start_sample: orig_start,
                orig_end_sample: orig_end,
            }],
            packed_samples: len,
            overlap_prefix_samples,
        }
    }

    fn push_span(&mut self, orig_start: u64, orig_end: u64, inter_span_gap: u64) {
        let packed_start = if self.spans.is_empty() {
            0
        } else {
            self.packed_samples + inter_span_gap
        };
        let len = orig_end - orig_start;
        let packed_end = packed_start + len;
        self.spans.push(SpanEntry {
            packed_start_sample: packed_start,
            packed_end_sample: packed_end,
            orig_start_sample: orig_start,
            orig_end_sample: orig_end,
        });
        self.packed_samples = packed_end;
    }

    fn finish(self) -> PlannedChunk {
        let start_sample = self.spans.first().map_or(0, |s| s.orig_start_sample);
        let end_sample = self.spans.last().map_or(0, |s| s.orig_end_sample);
        PlannedChunk {
            start_sample,
            end_sample,
            packed_samples: self.packed_samples,
            spans: self.spans,
            overlap_prefix_samples: self.overlap_prefix_samples,
        }
    }
}

/// Packs detected speech runs into bounded chunks with virtual timeline span maps.
///
/// Long silences (> 1.5 s) are excised and replaced by `limits.inter_span_gap_samples` zero
/// buffers between discrete runs packed into the same chunk. Single continuous runs exceeding
/// `limits.max_samples` are split at clean pauses when available, or at the quietest frame with
/// `limits.overlap_samples` of overlap so boundary words are not severed.
pub fn plan_chunks(
    spans: &[(u64, u64)],
    probs: &[u8],
    total_samples: u64,
    limits: ChunkLimits,
) -> Vec<PlannedChunk> {
    if spans.is_empty() {
        return Vec::new();
    }
    let max_samples = limits.max_samples.max(FRAME * 4);
    let target_samples = limits.target_samples.clamp(FRAME * 2, max_samples);
    let inter_span_gap = limits.inter_span_gap_samples.min(max_samples / 10);
    let overlap_samples = limits.overlap_samples.min(max_samples / 4);
    let underfill_threshold = target_samples * 3 / 4;

    // Group spans separated by <= GAP into contiguous speech runs.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for i in 0..spans.len() {
        match groups.last_mut() {
            Some(g) if spans[i].0.saturating_sub(spans[i - 1].1) <= GAP => g.1 = i,
            _ => groups.push((i, i)),
        }
    }

    let mut out: Vec<PlannedChunk> = Vec::new();
    let mut current: Option<ChunkBuilder> = None;

    for (k, &(a, b)) in groups.iter().enumerate() {
        let limit = match groups.get(k + 1) {
            Some(&(next, _)) => spans[next].0,
            None => total_samples,
        };
        let run_start = spans[a].0;
        let run_end = (spans[b].1 + GUARD).min(limit);
        if run_end <= run_start {
            continue;
        }
        let run_len = run_end - run_start;
        let run_spans = &spans[a..=b];

        if run_len <= max_samples {
            if let Some(builder) = current.as_mut() {
                let needed = builder.packed_samples + inter_span_gap + run_len;
                if needed <= target_samples
                    || (needed <= max_samples && builder.packed_samples < underfill_threshold)
                {
                    builder.push_span(run_start, run_end, inter_span_gap);
                    continue;
                }
                out.push(current.take().unwrap().finish());
            }
            let builder = ChunkBuilder::single(run_start, run_end, 0);
            if builder.packed_samples >= target_samples {
                out.push(builder.finish());
            } else {
                current = Some(builder);
            }
            continue;
        }

        // Flush any open bin before splitting a long continuous run.
        if let Some(builder) = current.take() {
            out.push(builder.finish());
        }

        let mut cursor = run_start;
        let mut overlap_prefix = 0u64;
        while cursor < run_end {
            if run_end - cursor <= max_samples {
                let builder = ChunkBuilder::single(cursor, run_end, overlap_prefix);
                if builder.packed_samples < target_samples {
                    current = Some(builder);
                } else {
                    out.push(builder.finish());
                }
                break;
            }
            let upper = (cursor + max_samples).min(run_end);
            let target = (cursor + target_samples).min(upper);
            let min_advance = overlap_samples.saturating_mul(2).max(FRAME);
            let lower = (cursor + target_samples * 65 / 100)
                .max(cursor + min_advance)
                .min(upper);

            if let Some(pause_cut) = best_pause(run_spans, lower, upper, target, MIN_PAUSE_CUT_GAP)
            {
                let cut = if pause_cut <= cursor {
                    upper
                } else {
                    pause_cut
                };
                out.push(ChunkBuilder::single(cursor, cut, overlap_prefix).finish());
                cursor = cut;
                overlap_prefix = 0;
            } else {
                let raw_cut = quietest(probs, target, upper).unwrap_or(upper);
                let cut = raw_cut.max(cursor + min_advance).min(upper);
                out.push(ChunkBuilder::single(cursor, cut, overlap_prefix).finish());
                let next_cursor = cut.saturating_sub(overlap_samples).max(cursor + 1);
                overlap_prefix = cut - next_cursor;
                cursor = next_cursor;
            }
        }
    }

    if let Some(builder) = current.take() {
        out.push(builder.finish());
    }
    out
}

/// Longest gap (>= `min_gap`) whose next span starts in `[lower, upper]`; ties go to the cut
/// nearest `target`, then the earlier one.
fn best_pause(
    spans: &[(u64, u64)],
    lower: u64,
    upper: u64,
    target: u64,
    min_gap: u64,
) -> Option<u64> {
    spans
        .windows(2)
        .map(|w| (w[1].0.saturating_sub(w[0].1), w[1].0))
        .filter(|&(gap, cut)| gap >= min_gap && cut >= lower && cut <= upper)
        .min_by_key(|&(gap, cut)| (std::cmp::Reverse(gap), cut.abs_diff(target), cut))
        .map(|(_, cut)| cut)
}

/// Cut just after the quietest frame in `[lo, hi]` (first one on a tie). None without probabilities.
fn quietest(probs: &[u8], lo: u64, hi: u64) -> Option<u64> {
    let first = (lo / FRAME) as usize;
    let last = ((hi / FRAME) as usize).min(probs.len().checked_sub(1)?);
    if first > last {
        return None;
    }
    let mut best = first;
    for f in first..=last {
        if probs[f] < probs[best] {
            best = f;
        }
    }
    Some(((best as u64 + 1) * FRAME).clamp(lo, hi))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probs(parts: &[(usize, u8)]) -> Vec<u8> {
        parts
            .iter()
            .flat_map(|&(n, v)| std::iter::repeat_n(v, n))
            .collect()
    }

    #[test]
    fn one_span_is_padded_and_clamped() {
        let p = probs(&[(100, 200), (100, 0)]);
        let spans = speech_spans(&p, 200 * 512);
        assert_eq!(spans, vec![(0, 100 * 512 + PAD)]);
    }

    #[test]
    fn sub_250ms_noise_blips_are_dropped() {
        // 7 frames = 224 ms (< 250 ms) is dropped; 8 frames = 256 ms is kept.
        assert!(speech_spans(&probs(&[(2, 255), (30, 0)]), 32 * 512).is_empty());
        assert!(speech_spans(&probs(&[(7, 255), (30, 0)]), 37 * 512).is_empty());
        let kept = speech_spans(&probs(&[(8, 255), (30, 0)]), 38 * 512);
        assert_eq!(kept, vec![(0, 8 * 512 + PAD)]);
    }

    #[test]
    fn hysteresis_band_clears_pending_silence_timer() {
        // Active speech (10 frames), short 5-frame dip below NEG_THRESHOLD, soft speech in
        // [89, 128) for 10 frames, then a 2-frame dip below NEG_THRESHOLD, then loud speech.
        // Without clearing temp_end inside [89, 128), frame 25 would see (25 - 10) >= 13 and
        // split the utterance prematurely at frame 10.
        let p = probs(&[(10, 200), (5, 20), (10, 100), (2, 20), (10, 200), (20, 0)]);
        let spans = speech_spans(&p, p.len() as u64 * 512);
        assert_eq!(spans, vec![(0, 37 * 512 + PAD)]);
    }

    #[test]
    fn short_run_is_one_chunk_with_guard() {
        let spans = vec![(16_000, 48_000), (60_000, 80_000)];
        let chunks = plan_chunks(&spans, &[], 1_000_000, ChunkLimits::default());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start_sample, 16_000);
        assert_eq!(chunks[0].end_sample, 80_000 + GUARD);
        assert_eq!(chunks[0].spans.len(), 1);
        assert_eq!(chunks[0].overlap_prefix_samples, 0);
    }

    #[test]
    fn separated_short_runs_bin_pack_into_one_chunk_with_span_map() {
        let spans = vec![(0, 100_000), (1_000_000, 1_100_000)];
        let chunks = plan_chunks(&spans, &[], 2_000_000, ChunkLimits::default());
        assert_eq!(chunks.len(), 1);
        let c = &chunks[0];
        assert!(c.is_valid(2_000_000));
        assert_eq!(c.spans.len(), 2);
        assert_eq!(
            c.spans[0],
            SpanEntry {
                packed_start_sample: 0,
                packed_end_sample: 100_000 + GUARD,
                orig_start_sample: 0,
                orig_end_sample: 100_000 + GUARD,
            }
        );
        let gap = DEFAULT_INTER_SPAN_GAP;
        assert_eq!(
            c.spans[1],
            SpanEntry {
                packed_start_sample: 100_000 + GUARD + gap,
                packed_end_sample: 200_000 + 2 * GUARD + gap,
                orig_start_sample: 1_000_000,
                orig_end_sample: 1_100_000 + GUARD,
            }
        );
    }

    #[test]
    fn ten_hour_fragmented_recording_packs_below_25_requests() {
        // 10 hours = 36,000 s. 600 discrete 5-15 s utterances (avg 10 s), spaced 60 s apart.
        let total_samples = 36_000 * SAMPLE_RATE;
        let spans: Vec<(u64, u64)> = (0..600u64)
            .map(|i| {
                let dur_secs = 5 + (i % 11); // 5..=15 s, average 10 s
                let start = i * 60 * SAMPLE_RATE;
                let end = start + dur_secs * SAMPLE_RATE;
                (start, end)
            })
            .collect();
        let limits = ChunkLimits::from_seconds(300, 720);
        let chunks = plan_chunks(&spans, &[], total_samples, limits);
        assert!(
            chunks.len() <= 25,
            "expected <= 25 packed chunks for 600 utterances, got {}",
            chunks.len()
        );
        // More than 95% request reduction vs 600 individual runs.
        assert!(chunks.len() * 20 < spans.len());
        let packed_span_count: usize = chunks.iter().map(|c| c.spans.len()).sum();
        assert_eq!(packed_span_count, spans.len());
        for c in &chunks {
            assert!(c.is_valid(total_samples));
            assert!(c.packed_samples <= limits.max_samples);
        }
    }

    #[test]
    fn continuous_monologue_splits_with_overlap() {
        let total = 20 * 60 * SAMPLE_RATE; // 20 min uninterrupted speech
        let spans = vec![(0, total)];
        let limits = ChunkLimits::from_seconds(300, 360);
        let chunks = plan_chunks(&spans, &[], total, limits);
        assert!(chunks.len() >= 4);
        assert_eq!(chunks.first().unwrap().start_sample, 0);
        assert_eq!(chunks.last().unwrap().end_sample, total);
        assert_eq!(chunks[0].overlap_prefix_samples, 0);
        for w in chunks.windows(2) {
            assert_eq!(w[1].overlap_prefix_samples, DEFAULT_OVERLAP_SAMPLES);
            assert_eq!(w[0].end_sample - w[1].start_sample, DEFAULT_OVERLAP_SAMPLES);
        }
        assert!(
            chunks
                .iter()
                .all(|c| c.packed_samples <= limits.max_samples)
        );
        assert!(chunks.iter().all(|c| c.is_valid(total)));
    }

    #[test]
    fn long_pause_inside_run_cuts_cleanly_without_overlap() {
        let limits = ChunkLimits::from_seconds(120, 170);
        // 1 s pause at 2.0 M samples (125 s), inside [78 s, 170 s].
        let spans = vec![(0, 2_000_000), (2_016_000, 6_400_000)];
        let chunks = plan_chunks(&spans, &[], 6_400_000, limits);
        assert_eq!(chunks[0].start_sample, 0);
        assert_eq!(chunks[0].end_sample, 2_016_000);
        assert_eq!(chunks[1].start_sample, 2_016_000);
        assert_eq!(chunks[1].overlap_prefix_samples, 0);
    }
}
