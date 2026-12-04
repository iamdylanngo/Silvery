//! "Who said what" (speaker diarization), on this computer.
//!
//! For each transcript line, a voiceprint (speaker embedding) is computed with the open-source
//! 3D-Speaker CAM++ model (ONNX, run with the pure-Rust `tract` engine). Voiceprints that sound alike
//! are grouped into Speaker 1, Speaker 2, …

use rustfft::{num_complex::Complex, FftPlanner};
use std::path::Path;
use tract_onnx::prelude::*;

pub const MODEL_FILE: &str = "speaker-campplus-zh-en.onnx";
pub const MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx";
pub const MODEL_MB: u32 = 28;

const RATE: usize = 16_000;
const MELS: usize = 80;

type Plan = std::sync::Arc<TypedRunnableModel>;

pub struct Voiceprints {
    plan: Plan,
    mel: Vec<Vec<(usize, f32)>>,
    window: Vec<f32>,
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
}

impl Voiceprints {
    pub fn load(model: &Path) -> Result<Self, String> {
        let mut m = tract_onnx::onnx().model_for_path(model).map_err(|e| format!("speaker model: {e}"))?;
        let t = m.symbols.sym("T");
        m.set_input_fact(0, f32::fact(&[1.to_dim(), t.to_dim(), MELS.to_dim()]).into())
            .map_err(|e| e.to_string())?;
        let plan = m
            .into_optimized()
            .and_then(|m| m.into_runnable())
            .map_err(|e| format!("speaker model: {e}"))?;
        let window: Vec<f32> = (0..400)
            .map(|i| (0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / 399.0).cos()).powf(0.85))
            .collect();
        Ok(Self { plan, mel: mel_banks(), window, fft: FftPlanner::new().plan_fft_forward(512) })
    }

    /// Kaldi-style log-mel filterbank features (25 ms frames, 10 ms hop), mean-normalised over time.
    fn fbank(&self, samples: &[f32]) -> Vec<[f32; MELS]> {
        if samples.len() < 400 {
            return Vec::new();
        }
        let frames = 1 + (samples.len() - 400) / 160;
        let mut out = Vec::with_capacity(frames);
        let mut buf = vec![Complex::new(0.0f32, 0.0); 512];
        for f in 0..frames {
            let s = &samples[f * 160..f * 160 + 400];
            // int16 scale like Kaldi, remove DC, pre-emphasis, Povey window
            let mut x: Vec<f32> = s.iter().map(|v| v * 32768.0).collect();
            let mean = x.iter().sum::<f32>() / 400.0;
            x.iter_mut().for_each(|v| *v -= mean);
            for i in (1..400).rev() {
                x[i] -= 0.97 * x[i - 1];
            }
            x[0] -= 0.97 * x[0];
            for (i, b) in buf.iter_mut().enumerate() {
                *b = Complex::new(if i < 400 { x[i] * self.window[i] } else { 0.0 }, 0.0);
            }
            self.fft.process(&mut buf);
            let power: Vec<f32> = buf[..257].iter().map(|c| c.norm_sqr()).collect();
            let mut row = [0f32; MELS];
            for (m, bank) in self.mel.iter().enumerate() {
                let e: f32 = bank.iter().map(|&(k, w)| power[k] * w).sum();
                row[m] = e.max(f32::EPSILON).ln();
            }
            out.push(row);
        }
        // cepstral mean normalisation
        let n = out.len() as f32;
        let mut mean = [0f32; MELS];
        for r in &out {
            for (m, v) in r.iter().enumerate() {
                mean[m] += v / n;
            }
        }
        for r in out.iter_mut() {
            for (m, v) in r.iter_mut().enumerate() {
                *v -= mean[m];
            }
        }
        out
    }

    /// A voiceprint (unit-length vector) for a piece of 16 kHz mono audio, or None if too short.
    pub fn voiceprint(&self, samples: &[f32]) -> Option<Vec<f32>> {
        let feats = self.fbank(samples);
        if feats.len() < 50 {
            return None; // under ~0.5 s: not enough voice to tell who it is
        }
        let flat: Vec<f32> = feats.iter().flat_map(|r| r.iter().copied()).collect();
        let input = tract_ndarray::Array3::from_shape_vec((1, feats.len(), MELS), flat).ok()?;
        let out = self.plan.run(tvec!(input.into_tensor().into())).ok()?;
        let emb: Vec<f32> = out[0].to_plain_array_view::<f32>().ok()?.iter().copied().collect();
        let norm = emb.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        Some(emb.into_iter().map(|v| v / norm).collect())
    }
}

/// Triangular mel filters (Kaldi: 80 bins, 20 Hz … 8 kHz, 512-point FFT at 16 kHz).
fn mel_banks() -> Vec<Vec<(usize, f32)>> {
    let mel = |f: f32| 1127.0 * (1.0 + f / 700.0).ln();
    let (lo, hi) = (mel(20.0), mel(RATE as f32 / 2.0));
    let delta = (hi - lo) / (MELS + 1) as f32;
    (0..MELS)
        .map(|m| {
            let (l, c, r) = (lo + m as f32 * delta, lo + (m + 1) as f32 * delta, lo + (m + 2) as f32 * delta);
            (0..256)
                .filter_map(|k| {
                    let f = mel(k as f32 * RATE as f32 / 512.0);
                    let w = if f > l && f <= c {
                        (f - l) / (c - l)
                    } else if f > c && f < r {
                        (r - f) / (r - c)
                    } else {
                        0.0
                    };
                    (w > 0.0).then_some((k, w))
                })
                .collect()
        })
        .collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Voices more alike than this (cosine similarity of voiceprints) are taken to be the same person.
pub const SAME_SPEAKER: f32 = 0.6;

/// A "speaker" heard only very briefly (one or two ~3 s voiceprints) is usually a real speaker whose
/// voice sounded a bit different for a moment: merge it into the most similar group, if similar enough.
fn merge_tiny_groups(prints: &[Vec<f32>], groups: &mut [u32]) {
    const TINY: usize = 2;
    const SIMILAR_ENOUGH: f32 = 0.45;
    loop {
        let k = groups.iter().copied().max().map(|m| m as usize + 1).unwrap_or(0);
        if k < 2 {
            return;
        }
        let dim = prints[0].len();
        let mut sums = vec![vec![0f32; dim]; k];
        let mut counts = vec![0usize; k];
        for (p, &g) in prints.iter().zip(groups.iter()) {
            counts[g as usize] += 1;
            for (s, v) in sums[g as usize].iter_mut().zip(p) {
                *s += v;
            }
        }
        for s in sums.iter_mut() {
            let n = s.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
            s.iter_mut().for_each(|v| *v /= n);
        }
        // The smallest tiny group, and the most similar bigger group to it.
        let Some(small) = (0..k).filter(|&g| counts[g] > 0 && counts[g] <= TINY).min_by_key(|&g| counts[g]) else { return };
        let best = (0..k)
            .filter(|&g| g != small && counts[g] > counts[small])
            .map(|g| (g, cosine(&sums[small], &sums[g])))
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        match best {
            Some((g, s)) if s >= SIMILAR_ENOUGH => {
                for x in groups.iter_mut() {
                    if *x as usize == small {
                        *x = g as u32;
                    }
                }
                // Renumber so group numbers stay 0..k-1 without gaps.
                for x in groups.iter_mut() {
                    if *x as usize > small {
                        *x -= 1;
                    }
                }
            }
            _ => return,
        }
    }
}

/// Group voiceprints by speaker: average-linkage clustering (Lance–Williams updates, so an hour of
/// audio stays quick). With `speakers` = Some(k), exactly k groups are made. Returns a group number
/// per voiceprint, numbered in order of first appearance.
pub fn cluster(v: &[Vec<f32>], threshold: f32, speakers: Option<usize>) -> Vec<u32> {
    let n = v.len();
    if n == 0 {
        return Vec::new();
    }
    let mut sim = vec![0f32; n * n];
    for i in 0..n {
        for j in i + 1..n {
            let s = cosine(&v[i], &v[j]);
            sim[i * n + j] = s;
            sim[j * n + i] = s;
        }
    }
    let mut size = vec![1usize; n];
    let mut alive = vec![true; n];
    let mut parent: Vec<usize> = (0..n).collect();
    let mut groups = n;
    loop {
        if let Some(k) = speakers {
            if groups <= k.max(1) {
                break;
            }
        }
        let floor = if speakers.is_some() { f32::NEG_INFINITY } else { threshold };
        let (mut best, mut ba, mut bb) = (floor, usize::MAX, usize::MAX);
        for a in 0..n {
            if !alive[a] {
                continue;
            }
            for b in a + 1..n {
                if alive[b] && sim[a * n + b] > best {
                    best = sim[a * n + b];
                    ba = a;
                    bb = b;
                }
            }
        }
        if ba == usize::MAX {
            break;
        }
        // Merge group bb into ba; average-linkage similarity to every other group.
        for c in 0..n {
            if alive[c] && c != ba && c != bb {
                let s = (size[ba] as f32 * sim[ba * n + c] + size[bb] as f32 * sim[bb * n + c])
                    / (size[ba] + size[bb]) as f32;
                sim[ba * n + c] = s;
                sim[c * n + ba] = s;
            }
        }
        size[ba] += size[bb];
        alive[bb] = false;
        for p in parent.iter_mut() {
            if *p == bb {
                *p = ba;
            }
        }
        groups -= 1;
    }
    let mut order: Vec<usize> = Vec::new();
    parent
        .iter()
        .map(|&g| match order.iter().position(|&o| o == g) {
            Some(k) => k as u32,
            None => {
                order.push(g);
                (order.len() - 1) as u32
            }
        })
        .collect()
}

/// Who is speaking when: one speaker per short window of the recording.
pub struct Timeline {
    centers_ms: Vec<i64>,
    labels: Vec<u32>,
}

impl Timeline {
    /// The speaker at a moment (from the nearest window with voice in it).
    pub fn speaker_at(&self, ms: i64) -> Option<u32> {
        if self.centers_ms.is_empty() {
            return None;
        }
        let i = self.centers_ms.partition_point(|&c| c < ms);
        let pick = if i == 0 {
            0
        } else if i >= self.centers_ms.len() {
            self.centers_ms.len() - 1
        } else if ms - self.centers_ms[i - 1] <= self.centers_ms[i] - ms {
            i - 1
        } else {
            i
        };
        Some(self.labels[pick])
    }

    /// The speaker heard most between two moments.
    pub fn majority(&self, start: i64, end: i64) -> Option<u32> {
        let mut counts: std::collections::HashMap<u32, usize> = Default::default();
        for (c, l) in self.centers_ms.iter().zip(&self.labels) {
            if *c >= start && *c <= end {
                *counts.entry(*l).or_default() += 1;
            }
        }
        counts
            .into_iter()
            .max_by_key(|(_, n)| *n)
            .map(|(l, _)| l)
            .or_else(|| self.speaker_at((start + end) / 2))
    }
}

/// Voiceprints for windows of `win` samples every `hop` samples that have someone talking in them.
/// Returns (window centre in ms, voiceprint).
fn window_prints(vp: &Voiceprints, audio: &[f32], win: usize, hop: usize) -> Vec<(i64, Vec<f32>)> {
    let rms = |s: &[f32]| (s.iter().map(|x| x * x).sum::<f32>() / s.len().max(1) as f32).sqrt();
    let mut starts: Vec<usize> = (0..audio.len().saturating_sub(win / 2)).step_by(hop.max(1)).collect();
    if starts.is_empty() && !audio.is_empty() {
        starts.push(0);
    }
    let levels: Vec<f32> = starts.iter().map(|&s| rms(&audio[s..(s + win).min(audio.len())])).collect();
    // Only windows where someone is talking: clearly louder than the room's background.
    let mut sorted = levels.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let loud = sorted.get(sorted.len() * 9 / 10).copied().unwrap_or(0.0);
    let floor = (0.15 * loud).max(0.003);
    let voiced: Vec<usize> = starts.iter().zip(&levels).filter(|(_, &lv)| lv >= floor).map(|(&s, _)| s).collect();
    // Spread the work over the processor cores.
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let per = voiced.len().div_ceil(threads).max(1);
    let mut out: Vec<(i64, Vec<f32>)> = Vec::with_capacity(voiced.len());
    std::thread::scope(|scope| {
        let handles: Vec<_> = voiced
            .chunks(per)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .filter_map(|&s| {
                            let e = (s + win).min(audio.len());
                            vp.voiceprint(&audio[s..e]).map(|p| (((s + e) / 2) as i64 * 1000 / RATE as i64, p))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for h in handles {
            out.extend(h.join().unwrap_or_default());
        }
    });
    out
}

/// Work out who speaks when (audio: 16 kHz mono).
/// 1. When: voiceprints of 1.5 s windows every 0.75 s.
/// 2. Who: neighbouring windows averaged into ~3 s voiceprints (more reliable), then grouped.
/// 3. Each 1.5 s window is matched to the closest speaker.
pub fn timeline(vp: &Voiceprints, audio: &[f32], speakers: Option<usize>) -> Timeline {
    let same: f32 = std::env::var("SILVERY_SAME_SPEAKER").ok().and_then(|v| v.parse().ok()).unwrap_or(SAME_SPEAKER);
    // Longer steps for very long meetings (over an hour), so it stays quick.
    let scale = (audio.len() / (RATE * 3_600) + 1).min(4);
    let hop = 12_000 * scale;
    let fine = window_prints(vp, audio, 24_000, hop);
    if fine.is_empty() {
        return Timeline { centers_ms: Vec::new(), labels: Vec::new() };
    }
    // ~3 s voiceprints: the average of up to 3 neighbouring windows with no gap between them.
    let step_ms = (hop * 1000 / RATE) as i64;
    let mut prints: Vec<Vec<f32>> = Vec::new();
    let mut i = 0;
    while i < fine.len() {
        let mut j = i + 1;
        while j < fine.len() && j - i < 3 && fine[j].0 - fine[j - 1].0 <= step_ms + 50 {
            j += 1;
        }
        let mut avg = vec![0f32; fine[i].1.len()];
        for (_, p) in &fine[i..j] {
            for (a, v) in avg.iter_mut().zip(p) {
                *a += v;
            }
        }
        let n = avg.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        avg.iter_mut().for_each(|v| *v /= n);
        prints.push(avg);
        i = j;
    }
    let mut groups = cluster(&prints, same, speakers);
    if speakers.is_none() {
        merge_tiny_groups(&prints, &mut groups);
    }
    let k = groups.iter().copied().max().map(|m| m as usize + 1).unwrap_or(0);
    // Each speaker's average voiceprint.
    let dim = prints[0].len();
    let mut centroids = vec![vec![0f32; dim]; k];
    for (p, &g) in prints.iter().zip(&groups) {
        for (c, v) in centroids[g as usize].iter_mut().zip(p) {
            *c += v;
        }
    }
    for c in centroids.iter_mut() {
        let n = c.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        c.iter_mut().for_each(|v| *v /= n);
    }
    let mut centers = Vec::with_capacity(fine.len());
    let mut labels = Vec::with_capacity(fine.len());
    for (t, p) in &fine {
        let best = (0..k)
            .max_by(|&a, &b| cosine(p, &centroids[a]).partial_cmp(&cosine(p, &centroids[b])).unwrap_or(std::cmp::Ordering::Equal))
            .unwrap_or(0);
        centers.push(*t);
        labels.push(best as u32);
    }
    // A lone window between two other speakers (often a change of speaker inside it) goes to the
    // closer of its two neighbours, not to a third person.
    for i in 1..labels.len().saturating_sub(1) {
        let (a, b, c) = (labels[i - 1], labels[i], labels[i + 1]);
        if b != a && b != c && a != c {
            let p = &fine[i].1;
            labels[i] = if cosine(p, &centroids[a as usize]) >= cosine(p, &centroids[c as usize]) { a } else { c };
        }
    }
    // Smooth out brief flickers: each window takes the most common speaker of its neighbourhood.
    let raw = labels.clone();
    for i in 0..labels.len() {
        let lo = i.saturating_sub(2);
        let hi = (i + 3).min(raw.len());
        let mut counts = std::collections::HashMap::<u32, usize>::new();
        for &l in &raw[lo..hi] {
            *counts.entry(l).or_default() += 1;
        }
        if let Some((l, n)) = counts.into_iter().max_by_key(|(_, n)| *n) {
            if n >= 3 {
                labels[i] = l;
            }
        }
    }
    // Number speakers in order of first appearance.
    let mut order: Vec<u32> = Vec::new();
    for &l in &labels {
        if !order.contains(&l) {
            order.push(l);
        }
    }
    let labels: Vec<u32> = labels.iter().map(|l| order.iter().position(|o| o == l).unwrap() as u32).collect();
    if std::env::var_os("SILVERY_TIMELINE").is_some() {
        for (c, l) in centers.iter().zip(&labels) {
            eprint!("{:.2}:S{} ", *c as f32 / 1000.0, l + 1);
        }
        eprintln!();
    }
    Timeline { centers_ms: centers, labels }
}

/// Rebuild a transcript into speaker turns: each word goes to whoever was speaking at that moment;
/// lines without word timings get the speaker heard most during them.
pub fn regroup(old: &[crate::model::Segment], tl: &Timeline) -> Vec<crate::model::Segment> {
    use crate::model::{Segment, Word};
    // Everything in order: single words (when word timings exist) or whole old lines.
    enum Item {
        Word(Word),
        Line(Segment),
    }
    let mut items: Vec<(Item, Option<u32>)> = Vec::new();
    for seg in old {
        if seg.words.is_empty() {
            let spk = tl.majority(seg.start_ms, seg.end_ms);
            items.push((Item::Line(seg.clone()), spk));
        } else {
            for w in &seg.words {
                // By the word's start: its end is often timed late (closing punctuation, pauses).
                items.push((Item::Word(w.clone()), tl.speaker_at(w.start_ms + 100)));
            }
        }
    }
    let n = items.len();
    // A lone word between two words of the same other speaker belongs to them.
    for i in 1..n.saturating_sub(1) {
        if matches!(items[i].0, Item::Word(_)) && items[i - 1].1 == items[i + 1].1 && items[i].1 != items[i - 1].1 {
            items[i].1 = items[i - 1].1;
        }
    }
    let mut pieces: Vec<Segment> = Vec::new();
    for (item, spk) in items {
        match item {
            Item::Line(seg) => pieces.push(Segment { speaker: spk, ..seg }),
            Item::Word(w) => match pieces.last_mut() {
                Some(p) if p.speaker == spk && !p.words.is_empty() => {
                    p.text.push_str(&w.text);
                    p.end_ms = w.end_ms.max(p.end_ms);
                    p.words.push(w);
                }
                _ => pieces.push(Segment {
                    start_ms: w.start_ms,
                    end_ms: w.end_ms,
                    text: w.text.clone(),
                    speaker: spk,
                    words: vec![w],
                }),
            },
        }
    }
    // Join a speaker's consecutive pieces into one turn (unless there's a long pause or it gets long).
    let mut out: Vec<Segment> = Vec::new();
    for mut p in pieces {
        p.text = p.text.trim().to_string();
        if p.text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last)
                if last.speaker == p.speaker
                    && p.start_ms - last.end_ms < 1_500
                    && last.text.len() + p.text.len() < 500 =>
            {
                last.text.push(' ');
                last.text.push_str(&p.text);
                last.end_ms = p.end_ms.max(last.end_ms);
                last.words.extend(p.words);
            }
            _ => out.push(p),
        }
    }
    out
}

/// Find who said what in a meeting: the transcript regrouped into speaker turns.
pub fn diarize(
    vp: &Voiceprints,
    audio: &[f32],
    transcript: &[crate::model::Segment],
    speakers: Option<usize>,
) -> Vec<crate::model::Segment> {
    let tl = timeline(vp, audio, speakers);
    regroup(transcript, &tl)
}

/// Download the speaker model once.
pub fn download(dest: &Path) -> Result<(), String> {
    use std::io::Read;
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let resp = ureq::get(MODEL_URL).call().map_err(|e| format!("Couldn't download the speaker model: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_body()
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Speaker model download interrupted: {e}"))?;
    if bytes.len() < 1_000_000 {
        return Err("The speaker model download was incomplete.".into());
    }
    let tmp = dest.with_extension("part");
    std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dest).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Segment, Word};

    fn unit(v: Vec<f32>) -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.into_iter().map(|x| x / n).collect()
    }

    #[test]
    fn groups_similar_voices_and_respects_a_chosen_count() {
        let a1 = unit(vec![1.0, 0.1, 0.0]);
        let a2 = unit(vec![0.9, 0.2, 0.0]);
        let b1 = unit(vec![0.0, 1.0, 0.1]);
        let b2 = unit(vec![0.1, 0.9, 0.0]);
        let v = vec![a1, b1, a2, b2];
        assert_eq!(cluster(&v, SAME_SPEAKER, None), vec![0, 1, 0, 1]);
        assert_eq!(cluster(&v, SAME_SPEAKER, Some(1)), vec![0, 0, 0, 0]);
    }

    #[test]
    fn regroups_words_into_speaker_turns() {
        // Speaker 0 until 2 s, then speaker 1.
        let tl = Timeline { centers_ms: vec![500, 1000, 1500, 2500, 3000, 3500], labels: vec![0, 0, 0, 1, 1, 1] };
        let w = |s: i64, t: &str| Word { start_ms: s, end_ms: s + 200, text: t.into() };
        let line = Segment {
            start_ms: 0,
            end_ms: 3800,
            text: "Hello there. Hi back.".into(),
            speaker: None,
            words: vec![w(400, " Hello"), w(900, " there."), w(2600, " Hi"), w(3100, " back.")],
        };
        let out = regroup(&[line], &tl);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].speaker, out[0].text.as_str()), (Some(0), "Hello there."));
        assert_eq!((out[1].speaker, out[1].text.as_str()), (Some(1), "Hi back."));
    }
}
