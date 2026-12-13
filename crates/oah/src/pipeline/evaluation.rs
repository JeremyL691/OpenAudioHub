use std::collections::HashMap;

use super::merge::{ChunkIn, Stored, merge};
use super::plan::{ChunkPolicy, MAX_CHUNK, plan_with_policy, speech_spans};
use crate::transcribe::Segment;

const RATE: u64 = 16_000;
const FRAME: u64 = 512;
const WORD: u64 = RATE / 5;
const MIN_BILLING: u64 = 10 * RATE;
const BURST_QUOTA: usize = 60;

#[derive(Debug, PartialEq)]
struct Metrics {
    requests: usize,
    billed_seconds: f64,
    simulated_429s: usize,
    duplicates: usize,
    missed: usize,
}

fn evaluate(total: u64, speech: &[(u64, u64)], policy: ChunkPolicy) -> Metrics {
    let mut vad = vec![0; total.div_ceil(FRAME) as usize];
    let mut words = Vec::new();
    for &(start, end) in speech {
        for sample in (start..end).step_by(FRAME as usize) {
            vad[(sample / FRAME) as usize] = 255;
        }
        let mut sample = start;
        while sample + WORD <= end {
            words.push((sample, sample + WORD, format!("word{}", words.len())));
            sample += WORD;
        }
    }
    let spans = speech_spans(&vad, total);
    let chunks = plan_with_policy(&spans, &vad, total, policy);
    let answers: Vec<_> = chunks
        .iter()
        .map(|&(start, end)| {
            let segments: Vec<_> = words
                .iter()
                .filter(|(a, b, _)| *a >= start && *b <= end)
                .map(|(a, b, text)| Segment {
                    start: (a - start) as f64 / RATE as f64,
                    end: (b - start) as f64 / RATE as f64,
                    text: text.clone(),
                    speaker: None,
                })
                .collect();
            Stored {
                text: segments
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                language: None,
                segments,
            }
        })
        .collect();
    let inputs: Vec<_> = chunks
        .iter()
        .zip(&answers)
        .enumerate()
        .map(|(index, (&(start_sample, end_sample), result))| ChunkIn {
            index,
            start_sample,
            end_sample,
            result,
        })
        .collect();
    let result = merge(&inputs);
    let mut counts = HashMap::<&str, usize>::new();
    for word in result.transcript.text.split_whitespace() {
        *counts.entry(word).or_default() += 1;
    }
    Metrics {
        requests: chunks.len(),
        billed_seconds: chunks
            .iter()
            .map(|&(a, b)| (b - a).max(MIN_BILLING))
            .sum::<u64>() as f64
            / RATE as f64,
        simulated_429s: chunks.len().saturating_sub(BURST_QUOTA),
        duplicates: counts.values().map(|n| n - 1).sum(),
        missed: words
            .iter()
            .filter(|(_, _, word)| !counts.contains_key(word.as_str()))
            .count(),
    }
}

#[test]
fn slicing_strategy_comparison() {
    let duration = 3_600 * RATE;
    let periodic: Vec<_> = (0..duration)
        .step_by((13 * RATE) as usize)
        .map(|start| (start, (start + 10 * RATE).min(duration)))
        .collect();
    let bursts: Vec<_> = (0..duration)
        .step_by((30 * RATE) as usize)
        .map(|start| (start, start + RATE))
        .collect();
    let patterns = [
        ("continuous", vec![(0, duration)]),
        ("10s speech + 3s pauses", periodic),
        ("1s speech + 29s silence", bursts),
        ("silence", vec![]),
    ];
    let strategies = [
        ("baseline", false, false),
        ("merge only", true, false),
        ("merge + overlap", true, true),
    ];
    println!(
        "pattern | strategy | requests | billed seconds | simulated 429s | duplicates | missed"
    );
    for (pattern, speech) in patterns {
        let measurements = strategies.map(|(name, join_short_runs, overlap_weak_cuts)| {
            let m = evaluate(
                duration,
                &speech,
                ChunkPolicy {
                    max_samples: MAX_CHUNK,
                    join_short_runs,
                    overlap_weak_cuts,
                },
            );
            println!(
                "{pattern} | {name} | {} | {:.2} | {} | {} | {}",
                m.requests, m.billed_seconds, m.simulated_429s, m.duplicates, m.missed,
            );
            m
        });
        let [baseline, merged, overlapped] = measurements;
        match pattern {
            "continuous" => {
                assert!(baseline.missed > 0);
                assert_eq!(overlapped.missed, 0);
                assert_eq!(overlapped.duplicates, 0);
            }
            "10s speech + 3s pauses" => {
                assert!(merged.requests < baseline.requests / 2);
                assert!(baseline.simulated_429s > 0);
                assert_eq!(overlapped.simulated_429s, 0);
                assert_eq!(overlapped.missed, 0);
            }
            "1s speech + 29s silence" => {
                assert_eq!(baseline, overlapped);
                assert_eq!(overlapped.missed, 0);
            }
            _ => assert_eq!(overlapped.requests, 0),
        }
    }
}
