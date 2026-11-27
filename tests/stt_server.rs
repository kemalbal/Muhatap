//! End-to-end test against a real whisper-server. Run with:
//! `MUHATAP_TEST_ENGINE_DIR=... MUHATAP_TEST_MODEL=... cargo test --test stt_server -- --ignored --nocapture`
//! Optional: `MUHATAP_TEST_STEREO` (default `D:\Muhatap-dev\assets\test_call_stereo.wav`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use muhatap::stt::live::{LiveEvent, LiveSession, WavAudioSource};
use muhatap::stt::postcall::{format_transcript, transcribe_wav};
use muhatap::stt::server::WhisperServer;
use muhatap::stt::{TranscribeOptions, Transcriber};

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set")))
}

fn opts() -> TranscribeOptions {
    TranscribeOptions {
        language: "tr".into(),
        prompt: "Alo, merhaba. Telefon görüşmesi. Örnek Emlak, daire, 2+1, 3+1.".into(),
        plus_room_counts: true,
    }
}

#[test]
#[ignore = "needs whisper-server and a model (MUHATAP_TEST_ENGINE_DIR, MUHATAP_TEST_MODEL)"]
fn whisper_server_end_to_end() {
    let t = Instant::now();
    let server = Arc::new(
        WhisperServer::start(&env_path("MUHATAP_TEST_ENGINE_DIR"), &env_path("MUHATAP_TEST_MODEL"), false).unwrap(),
    );
    println!("started {} in {:.1?}", server.describe(), t.elapsed());
    let stereo = std::env::var("MUHATAP_TEST_STEREO")
        .map_or_else(|_| PathBuf::from(r"D:\Muhatap-dev\assets\test_call_stereo.wav"), PathBuf::from);

    // Post-call.
    let t = Instant::now();
    let lines = transcribe_wav(&stereo, server.as_ref(), &opts(), &mut || true).unwrap();
    println!("post-call ({:.1?}):\n{}", t.elapsed(), format_transcript(&lines, "Me", "Them"));
    assert!(lines.len() >= 4, "{lines:?}");

    // Live, played 20x faster than real time.
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let t = Instant::now();
    let session = LiveSession::start(
        Box::new(WavAudioSource::open(&stereo, 20.0).unwrap()),
        server.clone(),
        opts(),
        Box::new(move |e| sink.lock().unwrap().push(e)),
    );
    session.join();
    println!("live ({:.1?}):", t.elapsed());
    let events = events.lock().unwrap();
    for e in events.iter() {
        println!("  {e:?}");
    }
    assert_eq!(events.last(), Some(&LiveEvent::Finished));
    let n = events.iter().filter(|e| matches!(e, LiveEvent::Line { .. })).count();
    assert!(n >= 4, "only {n} live lines");
}
