//! Speech spans from VAD probabilities, and the cut of speech into chunks (spec sections 8 and 9).
//! All positions are 16 kHz sample indexes.

const FRAME: u64 = 512;
/// Speech spans closer than this (1.5 s) belong to one run.
const GAP: u64 = 24_000;
/// Timestamp guard (50 ms) added after the last span of a run.
const GUARD: u64 = 800;
/// Target chunk length (120 s).
const TARGET: u64 = 1_920_000;
/// Hard limit per chunk (170 s), also the provider limit.
pub const MAX_CHUNK: u64 = 2_720_000;
/// Lower cut limit (78 s, 65% of the target).
const LOWER: u64 = 1_248_000;
const MAX_JOIN_GAP: u64 = 8 * 16_000;
const OVERLAP: u64 = 8_000;

#[derive(Clone, Copy)]
pub struct ChunkPolicy {
    pub max_samples: u64,
    pub join_short_runs: bool,
    pub overlap_weak_cuts: bool,
}

impl ChunkPolicy {
    pub fn for_model(provider: &crate::ai::Provider, model: &str) -> Self {
        let capability = provider.capability(model, true);
        let mut policy = Self::for_provider(&provider.name);
        if let Some(bytes) = capability.max_bytes {
            policy.max_samples = policy.max_samples.min(bytes.saturating_sub(44) / 2);
        }
        if let Some(seconds) = capability.max_duration_seconds {
            policy.max_samples = policy.max_samples.min(seconds.saturating_mul(16_000));
        }
        policy
    }

    pub fn for_provider(provider: &str) -> Self {
        let max_bytes = match provider {
            "ElevenLabs" => 128 * 1024 * 1024,
            "Google Gemini" | "OpenRouter" => 14 * 1024 * 1024,
            "SiliconFlow (China)" => 50_000_000,
            _ => crate::config::number("WHISPER_MAX_BYTES", 24 * 1024 * 1024, 1, 25 * 1024 * 1024)
                .unwrap_or(24 * 1024 * 1024),
        };
        Self {
            max_samples: MAX_CHUNK.min(max_bytes.saturating_sub(44) / 2).max(1),
            join_short_runs: true,
            overlap_weak_cuts: true,
        }
    }
}

// Byte thresholds from round(p * 255), and frame counts from the spec (32 ms frames).
const THRESHOLD: u8 = 128;
const NEG_THRESHOLD: u8 = 89;
const MIN_SPEECH_FRAMES: usize = 4;
const MIN_SILENCE_FRAMES: usize = 13;
const PAD: u64 = 4_000; // 250 ms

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
        } else if triggered && v < NEG_THRESHOLD {
            let te = *temp_end.get_or_insert(i);
            if i - te >= MIN_SILENCE_FRAMES {
                if te - start >= MIN_SPEECH_FRAMES {
                    raw.push((start, te));
                }
                triggered = false;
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

/// Chunk cuts `(start, end)` over the speech spans. Chunks are adjacent inside a run
/// and never cross a run boundary, so long silences are left out.
#[cfg(test)]
pub fn plan_chunks(spans: &[(u64, u64)], probs: &[u8], total_samples: u64) -> Vec<(u64, u64)> {
    plan_with_policy(
        spans,
        probs,
        total_samples,
        ChunkPolicy {
            max_samples: MAX_CHUNK,
            join_short_runs: false,
            overlap_weak_cuts: false,
        },
    )
}

pub fn plan_with_policy(
    spans: &[(u64, u64)],
    probs: &[u8],
    total_samples: u64,
    policy: ChunkPolicy,
) -> Vec<(u64, u64)> {
    let max_samples = policy.max_samples;
    let target = TARGET.min(max_samples);
    let lower_offset = LOWER.min(target);
    // Runs as (start, end, first span index, last span index).
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for i in 0..spans.len() {
        match groups.last_mut() {
            Some(g) if spans[i].0.saturating_sub(spans[i - 1].1) <= GAP => g.1 = i,
            _ => groups.push((i, i)),
        }
    }
    let mut out = Vec::new();
    for (k, &(a, b)) in groups.iter().enumerate() {
        let limit = match groups.get(k + 1) {
            Some(&(next, _)) => spans[next].0,
            None => total_samples,
        };
        let run_start = spans[a].0;
        let run_end = (spans[b].1 + GUARD).min(limit);
        let run_spans = &spans[a..=b];
        let mut cursor = run_start;
        while cursor < run_end {
            if run_end - cursor <= max_samples {
                out.push((cursor, run_end));
                break;
            }
            let lower = cursor + lower_offset;
            let upper = (cursor + max_samples).min(run_end);
            let pause = best_pause(run_spans, lower, upper, cursor + target);
            let cut = pause
                .or_else(|| quietest(probs, cursor + target, upper))
                .unwrap_or(upper);
            // Step 5 of the spec: never stall or go backwards.
            let cut = if cut <= cursor {
                run_end.min(cursor + max_samples)
            } else {
                cut
            };
            out.push((cursor, cut));
            let weak_cut = pause.is_none() && cut_probability(probs, cut) >= THRESHOLD;
            cursor = if weak_cut && policy.overlap_weak_cuts {
                cut - OVERLAP.min((cut - cursor) / 8)
            } else {
                cut
            };
        }
    }
    if !policy.join_short_runs {
        return out;
    }
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (start, end) in out {
        if let Some(previous) = joined.last_mut()
            && start >= previous.1
            && start - previous.1 <= MAX_JOIN_GAP
            && end - previous.0 <= target
        {
            previous.1 = end;
        } else {
            joined.push((start, end));
        }
    }
    joined
}

fn cut_probability(probs: &[u8], cut: u64) -> u8 {
    probs
        .get((cut.saturating_sub(1) / FRAME) as usize)
        .copied()
        .unwrap_or_default()
}

/// Longest gap whose next span starts in `[lower, upper]`; ties go to the cut nearest `target`, then the earlier one.
fn best_pause(spans: &[(u64, u64)], lower: u64, upper: u64, target: u64) -> Option<u64> {
    spans
        .windows(2)
        .map(|w| (w[1].0.saturating_sub(w[0].1), w[1].0))
        .filter(|&(_, cut)| cut >= lower && cut <= upper)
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

    #[test]
    fn adjacent_short_runs_keep_the_original_silence_and_fit_the_budget() {
        let spans = [(0, 160_000), (208_000, 368_000), (520_000, 680_000)];
        let policy = ChunkPolicy {
            max_samples: 400_000,
            join_short_runs: true,
            overlap_weak_cuts: true,
        };
        assert_eq!(
            plan_with_policy(&spans, &[], 696_000, policy),
            vec![(0, 368_800), (520_000, 680_800)]
        );
    }

    #[test]
    fn weak_speech_cut_overlaps_without_exceeding_the_upload_budget() {
        let final_sample = 16_000_000;
        let probs = vec![255; (final_sample / FRAME) as usize + 1];
        let policy = ChunkPolicy {
            max_samples: 1_000_000,
            join_short_runs: true,
            overlap_weak_cuts: true,
        };
        let chunks = plan_with_policy(&[(0, final_sample)], &probs, final_sample, policy);
        assert!(
            chunks
                .windows(2)
                .all(|pair| pair[0].1 - pair[1].0 == OVERLAP)
        );
        assert!(
            chunks
                .iter()
                .all(|(start, end)| end - start <= policy.max_samples)
        );
    }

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
    fn short_blip_is_dropped() {
        assert!(speech_spans(&probs(&[(2, 255), (30, 0)]), 32 * 512).is_empty());
    }

    #[test]
    fn short_run_is_one_chunk_with_guard() {
        let spans = vec![(16_000, 48_000), (60_000, 80_000)];
        assert_eq!(
            plan_chunks(&spans, &[], 1_000_000),
            vec![(16_000, 80_000 + GUARD)]
        );
    }

    #[test]
    fn long_speech_is_cut_adjacent_and_within_limits() {
        let total = 6_400_000;
        let spans = vec![(0, total)];
        let chunks = plan_chunks(&spans, &[], total);
        assert_eq!(chunks.first().map(|c| c.0), Some(0));
        assert_eq!(chunks.last().map(|c| c.1), Some(total));
        for w in chunks.windows(2) {
            assert_eq!(w[0].1, w[1].0);
        }
        assert!(chunks.iter().all(|c| c.1 - c.0 <= MAX_CHUNK));
    }

    #[test]
    fn long_pause_is_preferred_as_cut() {
        // A 1 s pause (inside a run) at 2.0 M samples, inside the 78 s to 170 s window.
        let spans = vec![(0, 2_000_000), (2_016_000, 6_400_000)];
        let chunks = plan_chunks(&spans, &[], 6_400_000);
        assert_eq!(chunks[0], (0, 2_016_000));
    }

    #[test]
    fn runs_are_separated_by_long_silence() {
        let spans = vec![(0, 100_000), (1_000_000, 1_100_000)];
        let chunks = plan_chunks(&spans, &[], 2_000_000);
        assert_eq!(
            chunks,
            vec![(0, 100_000 + GUARD), (1_000_000, 1_100_000 + GUARD)]
        );
    }
}
