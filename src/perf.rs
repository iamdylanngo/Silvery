//! Keeping Silvery smooth on slower computers.
//!
//! - Heavy work (speech-to-text, speaker detection, the AI on the processor) leaves one or two
//!   processor cores free, so the window never freezes.
//! - New text appears about every 7 s on fast computers and every 12 s on slower ones. Silvery starts
//!   with a guess and switches by itself when speech-to-text starts falling behind (or catches up).
//! - On slower computers the live sound wave is redrawn less often.

use std::sync::atomic::{AtomicBool, Ordering};

/// Seconds of audio per piece of text on fast and slower computers.
pub const FAST_CHUNK_SECS: usize = 7;
pub const SLOW_CHUNK_SECS: usize = 12;

/// Logical processors ("threads") on this computer.
pub fn cores() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

/// How many threads heavy background work may use: all but two (one on small computers),
/// so the window and the microphone always have room.
pub fn work_threads() -> usize {
    let n = cores();
    let free = if n >= 6 { 2 } else { 1 };
    n.saturating_sub(free).max(1)
}

/// Threads for the AI (Ollama) when it runs on the processor, or None to leave Ollama's choice
/// (on Macs it runs on the graphics chip). Ollama counts physical cores; most PCs have two threads per core.
pub fn ai_threads() -> Option<usize> {
    if cfg!(target_os = "macos") {
        return None;
    }
    Some((cores() / 2).saturating_sub(1).max(1))
}

/// Does speech-to-text run on the graphics chip in this build?
pub fn speech_on_gpu() -> bool {
    cfg!(target_os = "macos") || cfg!(feature = "vulkan") || cfg!(feature = "cuda")
}

/// A short description for Settings.
pub fn speech_engine_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Runs on the graphics chip (Metal)."
    } else if cfg!(feature = "cuda") {
        "Runs on the Nvidia graphics card (CUDA)."
    } else if cfg!(feature = "vulkan") {
        "Runs on the graphics chip (Vulkan) when the graphics driver supports it, otherwise on the processor."
    } else {
        "Runs on the processor."
    }
}

/// Starting guess: fast if speech-to-text has a graphics chip, or a processor with 8+ threads
/// and one of the light speech models.
pub fn starts_fast(whisper_model: &str) -> bool {
    speech_on_gpu() || (cores() >= 8 && (whisper_model.starts_with("base") || whisper_model == "tiny"))
}

static SLOW: AtomicBool = AtomicBool::new(false);

/// Is Silvery in its "slower computer" mode (12 s text, calmer redraws)?
pub fn slow() -> bool {
    SLOW.load(Ordering::Relaxed)
}

/// Seconds of audio per piece of text right now.
pub fn chunk_secs() -> usize {
    if slow() {
        SLOW_CHUNK_SECS
    } else {
        FAST_CHUNK_SECS
    }
}

/// How often (milliseconds) to redraw the live sound wave.
pub fn wave_redraw_ms() -> u64 {
    if slow() {
        120
    } else {
        50
    }
}

/// Make the starting guess (once per recording, as the speech model can change).
pub fn guess(whisper_model: &str) {
    if std::env::var("SILVERY_SLOW").is_ok() {
        SLOW.store(true, Ordering::Relaxed);
        return;
    }
    SLOW.store(!starts_fast(whisper_model), Ordering::Relaxed);
}

/// Speed tracker: each transcribed piece reports how long it took compared with its length.
#[derive(Default)]
pub struct Pace {
    /// Recent "time taken ÷ audio length" values (newest last).
    ratios: Vec<f32>,
}

impl Pace {
    /// Record one piece. `waiting` is how many pieces are still queued behind it.
    /// Returns Some(new mode) when Silvery switched between fast and slow.
    pub fn record(&mut self, audio_ms: u64, took_ms: u64, waiting: usize) -> Option<bool> {
        if audio_ms < 2000 || std::env::var("SILVERY_SLOW").is_ok() {
            return None;
        }
        let r = took_ms as f32 / audio_ms as f32;
        self.ratios.push(r);
        if self.ratios.len() > 4 {
            self.ratios.remove(0);
        }
        let was = slow();
        let now = decide(was, &self.ratios, waiting);
        if now != was {
            SLOW.store(now, Ordering::Relaxed);
            Some(now)
        } else {
            None
        }
    }

    /// Speech-to-text can't keep up even in slow mode (it takes longer than the audio itself).
    pub fn overloaded(&self) -> bool {
        slow() && self.ratios.len() >= 2 && self.ratios.iter().rev().take(2).all(|&r| r > 0.95)
    }
}

/// Slow down if a piece took over 40% of its length or pieces are piling up;
/// speed up again only after three pieces in a row took under 15%.
fn decide(slow_now: bool, ratios: &[f32], waiting: usize) -> bool {
    let last = *ratios.last().unwrap_or(&0.0);
    if !slow_now {
        last > 0.4 || waiting >= 2
    } else {
        let calm = ratios.len() >= 3 && ratios.iter().rev().take(3).all(|&r| r < 0.15);
        !(calm && waiting == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::decide;

    #[test]
    fn switches_to_slow_when_falling_behind_and_back_when_calm() {
        assert!(!decide(false, &[0.1], 0));
        assert!(decide(false, &[0.1, 0.5], 0), "a piece taking half its length → slow");
        assert!(decide(false, &[0.1], 2), "pieces piling up → slow");
        assert!(decide(true, &[0.5, 0.1, 0.1], 0), "only two calm pieces → stay slow");
        assert!(!decide(true, &[0.1, 0.1, 0.1], 0), "three calm pieces → fast again");
        assert!(decide(true, &[0.1, 0.1, 0.1], 1), "still a queue → stay slow");
    }
}
