mod console;
mod logging;
mod output;
mod term;

use anyhow::{Context, Result, bail};
use console::{ColorMode, Console};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::Parser;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Sample, SampleFormat, SupportedStreamConfig};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use hound::{SampleFormat as WavSampleFormat, WavSpec, WavWriter};
use output::{InteractiveOutput, OutputChannels};
use serde::Deserialize;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use term::{RawModeGuard, exit_on_ctrl_c};

const OPENROUTER_TRANSCRIBE_URL: &str = "https://openrouter.ai/api/v1/audio/transcriptions";
const MODEL: &str = "openai/whisper-large-v3-turbo";
const USD_PER_SECOND: f64 = 0.000003;
const SEK_PER_USD: f64 = 10.0;
const DEFAULT_DRY_RUN_TEXT: &str = "[dry-run] Mock transcript for UI testing.";

#[derive(Parser, Debug)]
#[command(
    name = "mywhisper",
    about = "Record voice and transcribe with Whisper via OpenRouter"
)]
struct Cli {
    /// ISO-639-1 language hint (optional; auto-detected if omitted)
    #[arg(short, long)]
    language: Option<String>,

    /// Start recording as soon as the program is ready (skip Enter to start)
    #[arg(short, long)]
    immediate: bool,

    /// Transcribe as soon as recording stops (skip confirm prompt)
    #[arg(short = 'y', long)]
    auto_send: bool,

    /// Write transcript to stdout (default when no output flags are given)
    #[arg(long)]
    stdout: bool,

    /// Copy transcript to the system clipboard
    #[arg(long)]
    clipboard: bool,

    /// Skip recording and API; use mock text to test output channels and prompts (no API key)
    #[arg(long)]
    dry_run: bool,

    /// Transcript text when using --dry-run
    #[arg(long, value_name = "TEXT")]
    dry_run_text: Option<String>,

    /// When to color stderr: auto (TTY), always, or never
    #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
    color: ColorMode,
}

#[derive(Debug, Deserialize)]
struct TranscriptionUsage {
    cost: Option<f64>,
    total_tokens: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    text: String,
    #[serde(default)]
    usage: Option<TranscriptionUsage>,
}

struct TranscriptionResult {
    text: String,
    usage: Option<TranscriptionUsage>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let console = Console::from_mode(cli.color);

    let mut usage_line: Option<String> = None;

    let text = if cli.dry_run {
        console.dry_run("no recording, no API call.");

        if !cli.auto_send {
            dry_run_recording_phase(cli.immediate, console)?;
        }

        if cli.auto_send {
            console.dry_run("skipping API call…");
        } else {
            console.prompt("Press Enter to transcribe, Escape to discard.");
            if !wait_enter_or_escape()? {
                console.neutral("Discarded without sending.");
                return Ok(());
            }
            console.dry_run("skipping API call…");
        }

        {
            let s = cli
                .dry_run_text
                .as_deref()
                .unwrap_or(DEFAULT_DRY_RUN_TEXT)
                .trim();
            if s.is_empty() {
                DEFAULT_DRY_RUN_TEXT.to_string()
            } else {
                s.to_string()
            }
        }
    } else {
        let api_key = std::env::var("OPENROUTER_API_KEY")
            .context("OPENROUTER_API_KEY environment variable is not set")?;

        let wav_bytes = record_wav(cli.immediate, console)?;
        let session = logging::SessionLog::save_recording(&wav_bytes, console)?;
        let duration = wav_duration_secs(&wav_bytes)?;
        let usd = duration * USD_PER_SECOND;
        let sek = usd * SEK_PER_USD;

        console.blank_line();
        console.metric(
            "Recording length:",
            &format_duration(duration),
        );
        console.metric_cost(&format_sek(sek), &format!("({})", format_usd(usd)));

        if cli.auto_send {
            console.active("Sending to OpenRouter…", None);
        } else {
            console.prompt("Press Enter to transcribe, Escape to discard.");
            if !wait_enter_or_escape()? {
                console.neutral("Discarded without sending.");
                return Ok(());
            }
            console.active("Sending to OpenRouter…", None);
        }
        let result = transcribe(&wav_bytes, &api_key, cli.language.as_deref())?;
        session.save_transcript(&result.text, console)?;
        usage_line = result.usage.as_ref().and_then(format_transcription_usage);
        result.text
    };

    let channels = OutputChannels::from_cli(cli.stdout, cli.clipboard);
    let output_channels_explicit = cli.stdout || cli.clipboard;
    let usage_footer = usage_line.as_deref();
    if cli.auto_send || output_channels_explicit {
        channels.deliver(&text, usage_footer, console)?;
    } else {
        match output::prompt_output_channel(&text, usage_footer, console)? {
            InteractiveOutput::Channels(choice) => choice.deliver(&text, usage_footer, console)?,
            InteractiveOutput::None => console.neutral("No output channel selected."),
        }
    }
    Ok(())
}

fn format_duration(secs: f64) -> String {
    if secs >= 60.0 {
        let minutes = (secs / 60.0).floor() as u32;
        let seconds = secs - f64::from(minutes) * 60.0;
        format!("{minutes}:{seconds:05.2}")
    } else {
        format!("{secs:.2} s")
    }
}

fn format_usd(amount: f64) -> String {
    if amount >= 0.01 {
        format!("${amount:.4} USD")
    } else {
        format!("${amount:.8} USD")
    }
}

fn format_sek(amount: f64) -> String {
    if amount >= 0.01 {
        format!("{amount:.4} SEK")
    } else if amount >= 0.000_1 {
        format!("{amount:.6} SEK")
    } else {
        format!("{amount:.8} SEK")
    }
}

fn format_transcription_usage(usage: &TranscriptionUsage) -> Option<String> {
    let mut parts = Vec::new();

    if let Some(total) = usage.total_tokens {
        match (usage.input_tokens, usage.output_tokens) {
            (Some(input), Some(output)) => {
                parts.push(format!("{total} tokens ({input} in / {output} out)"));
            }
            _ => parts.push(format!("{total} tokens")),
        }
    } else if let Some(seconds) = usage.seconds {
        parts.push(format!("{seconds:.1} s audio billed"));
    }

    if let Some(cost) = usage.cost {
        let sek = cost * SEK_PER_USD;
        parts.push(format!("{} (~{})", format_usd(cost), format_sek(sek)));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn wait_enter_prompt(message: &str, console: Console) -> Result<()> {
    console.write_prompt(message)?;
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("failed to read Enter from stdin")?;
    Ok(())
}

fn wait_enter_or_escape() -> Result<bool> {
    let _raw = RawModeGuard::new()?;
    read_enter_or_escape_loop()
}

fn read_enter_or_escape_loop() -> Result<bool> {
    loop {
        if event::poll(Duration::from_millis(100)).context("failed to poll keyboard")? {
            if let Event::Key(key) = event::read().context("failed to read keyboard event")? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                exit_on_ctrl_c(&key);
                match key.code {
                    KeyCode::Enter => return Ok(true),
                    KeyCode::Esc => return Ok(false),
                    _ => {}
                }
            }
        }
    }
}

fn run_recording_controls(paused: Arc<AtomicBool>, console: Console) -> Result<()> {
    let _raw = RawModeGuard::new()?;
    recording_control_loop(&paused, console)
}

/// Simulates the pre-record and record UX without a microphone (dry-run only).
fn dry_run_recording_phase(immediate: bool, console: Console) -> Result<()> {
    console.dry_run("no microphone (simulated).");

    if immediate {
        console.controls("Ready — dry-run recording now. Esc stop · Enter or Space pause/unpause");
    } else {
        console.controls("Controls: Enter start · Esc stop · Enter or Space pause/unpause");
        wait_enter_prompt("Press Enter to start recording… ", console)?;
    }

    console.active(
        "Dry-run recording…",
        Some("Esc to stop · Enter or Space to pause/unpause"),
    );

    struct ActiveTimer {
        paused: bool,
        active_elapsed: Duration,
        segment_start: Instant,
    }

    impl ActiveTimer {
        fn new() -> Self {
            Self {
                paused: false,
                active_elapsed: Duration::ZERO,
                segment_start: Instant::now(),
            }
        }

        fn active_secs(&self) -> f64 {
            let active = if self.paused {
                self.active_elapsed
            } else {
                self.active_elapsed + self.segment_start.elapsed()
            };
            active.as_secs_f64()
        }

        fn toggle_pause(&mut self) {
            let now = Instant::now();
            if self.paused {
                self.segment_start = now;
                self.paused = false;
            } else {
                self.active_elapsed += now.duration_since(self.segment_start);
                self.paused = true;
            }
        }
    }

    let mut timer = ActiveTimer::new();
    let mut last_whole_sec: Option<u64> = None;

    let _raw = RawModeGuard::new()?;
    loop {
        let secs = timer.active_secs();
        let whole = secs.floor() as u64;
        if !timer.paused && last_whole_sec != Some(whole) {
            last_whole_sec = Some(whole);
            console.dry_run_progress(&format_duration(secs));
        }

        if event::poll(Duration::from_millis(50)).context("failed to poll keyboard")? {
            if let Event::Key(key) = event::read().context("failed to read keyboard event")? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                exit_on_ctrl_c(&key);
                match key.code {
                    KeyCode::Esc => break,
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        timer.toggle_pause();
                        if timer.paused {
                            console.paused_with_duration(&format_duration(timer.active_secs()));
                        } else {
                            console.resumed();
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn recording_control_loop(paused: &Arc<AtomicBool>, console: Console) -> Result<()> {
    console.active(
        "Recording…",
        Some("Enter or Escape to stop · Space to pause/unpause"),
    );

    loop {
        if event::poll(Duration::from_millis(50)).context("failed to poll keyboard")? {
            if let Event::Key(key) = event::read().context("failed to read keyboard event")? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                exit_on_ctrl_c(&key);
                match key.code {
                    KeyCode::Enter | KeyCode::Esc => break,
                    KeyCode::Char(' ') => {
                        let now_paused = !paused.load(Ordering::Relaxed);
                        paused.store(now_paused, Ordering::Relaxed);
                        if now_paused {
                            console.paused();
                        } else {
                            console.resumed();
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn wav_duration_secs(wav: &[u8]) -> Result<f64> {
    let reader = hound::WavReader::new(std::io::Cursor::new(wav)).context("invalid WAV")?;
    let spec = reader.spec();
    let frames = reader.len() as f64 / f64::from(spec.channels);
    Ok(frames / spec.sample_rate as f64)
}

fn record_wav(start_immediately: bool, console: Console) -> Result<Vec<u8>> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("no default input device (microphone) found")?;

    let device_name = device.name().unwrap_or_else(|_| "unknown".into());
    console.context_device(&device_name);

    if start_immediately {
        console.controls("Ready — recording now. Enter/Esc stop · Space pause");
    } else {
        console.controls("Controls: Enter start · Enter/Esc stop · Space pause");
        wait_enter_prompt("Press Enter to start recording… ", console)?;
    }

    let config = device
        .default_input_config()
        .context("failed to read default input config")?;
    let sample_rate = config.sample_rate().0;
    let channels = config.channels();

    let samples: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let paused = Arc::new(AtomicBool::new(false));

    let stream = build_input_stream(
        &device,
        config,
        Arc::clone(&samples),
        Arc::clone(&paused),
        console,
    )?;
    stream.play().context("failed to start audio stream")?;

    run_recording_controls(paused, console)?;
    drop(stream);

    let samples = samples
        .lock()
        .map_err(|_| anyhow::anyhow!("audio buffer poisoned"))?;
    if samples.is_empty() {
        bail!("no audio captured; check microphone permissions and input level");
    }
    // macOS delivers all-zero buffers (not an error) when the terminal lacks mic permission.
    if samples.iter().all(|s| s.abs() <= f32::EPSILON) {
        bail!(
            "microphone input was completely silent; on macOS, allow your terminal app under \
             System Settings › Privacy & Security › Microphone"
        );
    }

    encode_wav(&samples, sample_rate, channels)
}

fn build_input_stream(
    device: &cpal::Device,
    config: SupportedStreamConfig,
    samples: Arc<Mutex<Vec<f32>>>,
    paused: Arc<AtomicBool>,
    console: Console,
) -> Result<cpal::Stream> {
    let sample_format = config.sample_format();
    let stream_config: cpal::StreamConfig = config.clone().into();

    let err_fn = move |err: cpal::StreamError| console.stream_error(&format!("{err}"));

    let stream = match sample_format {
        SampleFormat::F32 => {
            let paused = Arc::clone(&paused);
            device.build_input_stream(
                &stream_config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    append_samples(data, &samples, &paused);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let paused = Arc::clone(&paused);
            device.build_input_stream(
                &stream_config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    let chunk: Vec<f32> =
                        data.iter().map(|&s| Sample::to_sample::<f32>(s)).collect();
                    append_samples(&chunk, &samples, &paused);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let paused = Arc::clone(&paused);
            device.build_input_stream(
                &stream_config,
                move |data: &[u16], _: &cpal::InputCallbackInfo| {
                    let chunk: Vec<f32> =
                        data.iter().map(|&s| Sample::to_sample::<f32>(s)).collect();
                    append_samples(&chunk, &samples, &paused);
                },
                err_fn,
                None,
            )
        }
        other => bail!("unsupported sample format: {other:?}"),
    }
    .context("failed to build input stream")?;

    Ok(stream)
}

fn append_samples(data: &[f32], samples: &Arc<Mutex<Vec<f32>>>, paused: &Arc<AtomicBool>) {
    if paused.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut buf) = samples.lock() {
        buf.extend_from_slice(data);
    }
}

fn encode_wav(samples: &[f32], sample_rate: u32, channels: u16) -> Result<Vec<u8>> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let spec = WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: WavSampleFormat::Int,
        };
        let mut writer =
            WavWriter::new(&mut cursor, spec).context("failed to create WAV writer")?;
        for &sample in samples {
            let clamped = sample.clamp(-1.0, 1.0);
            let int_sample = (clamped * i16::MAX as f32) as i16;
            writer
                .write_sample(int_sample)
                .context("failed to write WAV sample")?;
        }
        writer.finalize().context("failed to finalize WAV")?;
    }
    Ok(cursor.into_inner())
}

fn transcribe(wav_bytes: &[u8], api_key: &str, language: Option<&str>) -> Result<TranscriptionResult> {
    let audio_b64 = STANDARD.encode(wav_bytes);

    let mut body = serde_json::json!({
        "model": MODEL,
        "input_audio": {
            "data": audio_b64,
            "format": "wav"
        }
    });
    if let Some(lang) = language {
        body["language"] = serde_json::Value::String(lang.to_string());
    }

    let client = reqwest::blocking::Client::new();
    let response = client
        .post(OPENROUTER_TRANSCRIBE_URL)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .context("HTTP request to OpenRouter failed")?;

    let status = response.status();
    let response_text = response
        .text()
        .context("failed to read OpenRouter response body")?;

    if !status.is_success() {
        bail!("OpenRouter API error ({status}): {response_text}");
    }

    let parsed: TranscriptionResponse = serde_json::from_str(&response_text)
        .with_context(|| format!("unexpected response JSON: {response_text}"))?;

    Ok(TranscriptionResult {
        text: parsed.text.trim().to_string(),
        usage: parsed.usage,
    })
}
