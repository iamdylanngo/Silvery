// No console window behind the app on Windows (release builds).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Silvery — private meeting notes for macOS, Windows and Linux. Records, transcribes on the computer and summarises
//! with a local LLM through Ollama.

mod app;
mod audio;
mod llm;
mod markdown;
mod menu;
mod mic;
mod platform;
mod playback;
mod model;
mod perf;
mod speakers;
mod theme;
mod transcribe;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub const APP_NAME: &str = "Silvery";

/// The Silvery logo (assets/logo.svg rendered at 256 px), as width, height and RGBA pixels.
pub fn logo_rgba() -> (u32, u32, Vec<u8>) {
    let img = image::load_from_memory(include_bytes!("../assets/logo-256.png"))
        .expect("logo image")
        .to_rgba8();
    let (w, h) = img.dimensions();
    (w, h, img.into_raw())
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let shot_path = args
        .iter()
        .position(|a| a == "--screenshot")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from);

    if let Some(i) = args.iter().position(|a| a == "--play-check") {
        // Plays a WAV silently (volume 0) for 1.5 s and reports how far playback moved.
        let path = std::path::PathBuf::from(args.get(i + 1).expect("--play-check <file.wav>"));
        let dir = path.parent().unwrap_or(std::path::Path::new(".")).to_path_buf();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        match playback::Player::load("check", &dir, &[name]) {
            Some(mut p) => {
                p.set_volume(0.0);
                p.play(&egui::Context::default());
                std::thread::sleep(std::time::Duration::from_millis(1500));
                println!(
                    "length {} ms, played to {} ms, playing: {}, error: {:?}",
                    p.duration_ms(),
                    p.position_ms(),
                    p.is_playing(),
                    p.error
                );
            }
            None => println!("no audio in {}", path.display()),
        }
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--meeting-test") {
        // --meeting-test <a.wav> <b.wav> …: joins the clips into one meeting (0.6 s apart), transcribes
        // it in 7 s pieces like the app, finds the speakers, then writes the summary with the names.
        // SILVERY_RENAME="0=Anna" gives Speaker 1 a name first.
        let store = model::Store::new(false);
        let mut settings = store.load_settings();
        if let Ok(v) = std::env::var("SILVERY_WHISPER_MODEL") {
            settings.whisper_model = v;
        }
        if let Ok(v) = std::env::var("SILVERY_LANGUAGE") {
            settings.language = v;
        }
        let mut pcm: Vec<i16> = Vec::new();
        for f in &args[i + 1..] {
            let _ = playback::read_wav_into(std::path::Path::new(f), &mut pcm);
            pcm.extend(std::iter::repeat_n(0i16, 9_600));
        }
        let audio: Vec<f32> = pcm.iter().map(|&s| s as f32 / 32768.0).collect();
        println!("meeting: {:.1} s of audio", audio.len() as f32 / 16_000.0);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = transcribe::spawn_worker(tx, egui::Context::default());
        let chunk = 7 * 16_000;
        let mut jobs = 0;
        for (k, piece) in audio.chunks(chunk).enumerate() {
            let _ = worker.send(transcribe::Cmd::Job(transcribe::Job {
                meeting_id: "test".into(),
                offset_ms: (k * chunk) as i64 * 1000 / 16_000,
                samples: piece.to_vec(),
                model_path: store.whisper_path(&settings.whisper_model),
                language: settings.language.clone(),
            }));
            jobs += 1;
        }
        let mut m = model::Meeting::new();
        while jobs > 0 {
            match rx.recv() {
                Ok(app::Msg::Transcribe(transcribe::Out::Segments { segments, timing, .. })) => {
                    // How fast speech-to-text runs here (Silvery uses 12 s pieces above 0.4).
                    if let Some((a, t)) = timing {
                        println!("piece: {a} ms of audio took {t} ms (ratio {:.2}, {} threads)", t as f32 / a as f32, perf::work_threads());
                    }
                    m.transcript.extend(segments);
                    jobs -= 1;
                }
                Ok(app::Msg::Transcribe(transcribe::Out::Error(e))) => {
                    println!("transcription error: {e}");
                    jobs -= 1;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        m.transcript.sort_by_key(|s| s.start_ms);
        let model_path = store.models_dir().join(speakers::MODEL_FILE);
        if !model_path.exists() {
            println!("downloading the voice model…");
            if let Err(e) = speakers::download(&model_path) {
                println!("{e}");
                return Ok(());
            }
        }
        let t0 = std::time::Instant::now();
        let vp = speakers::Voiceprints::load(&model_path).expect("voice model");
        let want = std::env::var("SILVERY_SPEAKERS").ok().and_then(|v| v.parse().ok());
        m.transcript = speakers::diarize(&vp, &audio, &m.transcript, want);
        println!("speakers found in {:.1} s", t0.elapsed().as_secs_f32());
        if let Ok(r) = std::env::var("SILVERY_RENAME") {
            if let Some((k, v)) = r.split_once('=') {
                if let Ok(k) = k.parse() {
                    m.speaker_names.insert(k, v.to_string());
                }
            }
        }
        print!("{}", m.transcript_text());
        if std::env::var_os("SILVERY_WORDS").is_some() {
            for s in &m.transcript {
                for w in &s.words {
                    println!("   {:>6}-{:<6} S{} {}", w.start_ms, w.end_ms, s.speaker.map(|x| x + 1).unwrap_or(0), w.text);
                }
            }
        }
        if let Ok(models) = llm::list_models(&settings.ollama_url) {
            let model = if models.contains(&settings.model) { settings.model.clone() } else { llm::pick_default(&models).unwrap_or_default() };
            println!("--- summary ({model})");
            let _ = llm::chat_stream(&settings.ollama_url, &model, &llm::summary_messages(&m, 0, None), |d| {
                print!("{d}");
                true
            });
            println!();
        }
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--speaker-test") {
        // --speaker-test <model.onnx> <line1.wav> <line2.wav> …: each WAV (16 kHz mono 16-bit) is one
        // transcript line; prints which speaker each line was given.
        let model = std::path::PathBuf::from(&args[i + 1]);
        let t0 = std::time::Instant::now();
        let vp = match speakers::Voiceprints::load(&model) {
            Ok(v) => v,
            Err(e) => {
                println!("{e}");
                return Ok(());
            }
        };
        println!("model loaded in {:.1}s", t0.elapsed().as_secs_f32());
        let mut audio: Vec<f32> = Vec::new();
        let mut lines = Vec::new();
        for f in &args[i + 2..] {
            let mut pcm = Vec::new();
            let path = std::path::Path::new(f);
            let _ = playback::read_wav_into(path, &mut pcm);
            let start = audio.len() as i64 * 1000 / 16_000;
            audio.extend(pcm.iter().map(|&s| s as f32 / 32768.0));
            lines.push((start, audio.len() as i64 * 1000 / 16_000));
        }
        let t1 = std::time::Instant::now();
        let want = std::env::var("SILVERY_SPEAKERS").ok().and_then(|v| v.parse().ok());
        // Each clip is one line (no word timings), so each line gets the speaker heard most in it.
        let tl = speakers::timeline(&vp, &audio, want);
        println!("diarized {} lines in {:.2}s", lines.len(), t1.elapsed().as_secs_f32());
        for (f, (s, e)) in args[i + 2..].iter().zip(&lines) {
            println!("Speaker {}  {}", tl.majority(*s, *e).map(|n| (n + 1).to_string()).unwrap_or("?".into()), f);
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--install-app") {
        match mic::install_bundle() {
            Ok(p) => println!("installed {}", p.display()),
            Err(e) => println!("install failed: {e}"),
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--mic-check") {
        // Listens for 3 seconds (nothing is saved) and reports whether sound arrived.
        println!("permission: {:?}", mic::permission());
        if args.iter().any(|a| a == "--ask") {
            let (tx, rx) = std::sync::mpsc::channel();
            mic::request(move |g| {
                let _ = tx.send(g);
            });
            println!("asked, granted: {:?}", rx.recv_timeout(std::time::Duration::from_secs(20)));
            println!("permission now: {:?}", mic::permission());
        }
        println!("inputs: {:?}  default: {:?}", mic::input_names(), mic::default_name());
        match audio::Recorder::start(egui::Context::default(), "") {
            Ok(r) => {
                std::thread::sleep(std::time::Duration::from_secs(3));
                println!(
                    "device: {}  samples: {}  heard anything: {}  peak: {:.4}",
                    r.device,
                    r.len(),
                    r.heard_anything(),
                    r.recent_peak(3.0)
                );
            }
            Err(e) => println!("could not start: {e}"),
        }
        return Ok(());
    }
    if args.iter().any(|a| a == "--self-test") {
        self_test(&args);
        return Ok(());
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size([1240.0, 800.0])
        .with_min_inner_size([860.0, 560.0]);
    {
        let (width, height, rgba) = logo_rgba();
        viewport = viewport.with_icon(Arc::new(egui::IconData { rgba, width, height }));
    }

    let mut options = eframe::NativeOptions::default();
    if shot_path.is_some() {
        viewport = viewport.with_active(false);
        // For checks: SILVERY_WINDOW_SIZE=900x640 pictures the window at another size.
        if let Some((w, h)) = std::env::var("SILVERY_WINDOW_SIZE").ok().and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?))
        }) {
            viewport = viewport.with_inner_size([w, h]);
        }
        #[cfg(target_os = "windows")]
        {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
        #[cfg(target_os = "macos")]
        {
            options.event_loop_builder = Some(Box::new(|b| {
                use winit::platform::macos::EventLoopBuilderExtMacOS;
                b.with_activate_ignoring_other_apps(false);
            }));
        }
        options.run_and_return = false;
    }
    options.viewport = viewport;

    let shot = shot_path.map(|path| app::ScreenshotPlan {
        path,
        frames: 120,
        done: Arc::new(AtomicBool::new(false)),
        requested: false,
    });

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, shot)))),
    )
}

/// Checks the AI and speech engines without opening the window:
/// `--self-test [speech.wav]`.
fn self_test(args: &[String]) {
    let store = model::Store::new(false);
    let mut settings = store.load_settings();
    // For checks: SILVERY_WHISPER_MODEL, SILVERY_LANGUAGE (e.g. vi) and SILVERY_NOTES_LANGUAGE
    // (a code, e.g. vi) override the saved settings without changing them.
    if let Ok(v) = std::env::var("SILVERY_WHISPER_MODEL") {
        settings.whisper_model = v;
    }
    if let Ok(v) = std::env::var("SILVERY_LANGUAGE") {
        settings.language = v;
    }
    let notes_language = std::env::var("SILVERY_NOTES_LANGUAGE").ok();
    println!("Ollama at {}", settings.ollama_url);
    match llm::list_models(&settings.ollama_url) {
        Ok(models) => {
            println!("models: {models:?}");
            let model = if models.contains(&settings.model) {
                settings.model.clone()
            } else {
                llm::pick_default(&models).unwrap_or_default()
            };
            println!("--- summary with {model} ---");
            let mut m = model::sample_meeting();
            m.summary.clear();
            // SILVERY_SAMPLE_TEXT replaces the example transcript (e.g. to test another language).
            // SILVERY_SAMPLE_SPOKEN says which language it is (as the speech engine would detect it).
            if let Ok(text) = std::env::var("SILVERY_SAMPLE_TEXT") {
                m.notes.clear();
                m.transcript = vec![model::Segment { start_ms: 0, end_ms: 10_000, text, speaker: None, words: Vec::new() }];
                if let Ok(code) = std::env::var("SILVERY_SAMPLE_SPOKEN") {
                    m.spoken.insert(code, 30);
                }
            }
            let notes_lang = llm::notes_language_for(notes_language.as_deref().unwrap_or("auto"), &m);
            println!("notes language: {}", notes_lang.as_deref().unwrap_or("same as the meeting (English)"));
            let t0 = std::time::Instant::now();
            let r = llm::chat_stream(&settings.ollama_url, &model, &llm::summary_messages(&m, 0, notes_lang.as_deref()), |d| {
                print!("{d}");
                use std::io::Write;
                let _ = std::io::stdout().flush();
                true
            });
            println!("\n--- result: {r:?} in {:.1}s ---", t0.elapsed().as_secs_f32());
        }
        Err(e) => println!("AI check failed: {e}"),
    }
    if let Some(wav) = args.iter().skip_while(|a| *a != "--self-test").nth(1) {
        let path = store.whisper_path(&settings.whisper_model);
        if !path.exists() {
            println!("downloading speech model {}…", settings.whisper_model);
            if let Err(e) = transcribe::download(&settings.whisper_model, path.clone(), |_| {}) {
                println!("download failed: {e}");
                return;
            }
        }
        let bytes = std::fs::read(wav).expect("read wav");
        // 16-bit mono 16 kHz PCM after the "data" chunk header
        let start = bytes.windows(4).position(|w| w == b"data").map(|p| p + 8).unwrap_or(44);
        let samples: Vec<f32> = bytes[start..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
            .collect();
        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let w = transcribe::spawn_worker(tx, ctx);
        let t0 = std::time::Instant::now();
        let _ = w.send(transcribe::Cmd::Job(transcribe::Job {
            meeting_id: "test".into(),
            offset_ms: 0,
            samples,
            model_path: path,
            language: settings.language.clone(),
        }));
        while let Ok(msg) = rx.recv() {
            if let app::Msg::Transcribe(out) = msg {
                match out {
                    transcribe::Out::Segments { segments, lang, .. } => {
                        for s in segments {
                            println!("[{}] {}", model::fmt_clock(s.start_ms), s.text);
                        }
                        println!("spoken language: {}", lang.as_deref().unwrap_or("unknown"));
                        println!("transcribed in {:.1}s", t0.elapsed().as_secs_f32());
                        break;
                    }
                    transcribe::Out::Error(e) => {
                        println!("transcription error: {e}");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}
