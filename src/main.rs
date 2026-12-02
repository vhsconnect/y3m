mod audio;
mod channel;
mod hub;
mod ipc;
mod state;
mod stt;
mod terminal;
mod tmux;

use std::fs;
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, anyhow, bail};

const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin";

const USAGE: &str = "\
usage:
  y3m                       run the hub
  y3m ptt <down|up|toggle>  drive push-to-talk in the running hub
  y3m pin <pane-id>         send dictation to one tmux pane, e.g. %12
  y3m unpin                 follow the focused tmux pane again
  y3m view <session>        show a tmux session in the hub
  y3m duck <0-100>          playback volume while speaking, in percent
  y3m channel <tmux|window> send transcripts to a tmux pane, or type them into the focused window
  y3m fetch-model           download the speech model";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let result = match arguments.first().map(String::as_str) {
        None => run_hub(),
        Some("fetch-model") if arguments.len() == 1 => fetch_model(),
        Some(_) => ipc::Command::parse(&arguments.join(" "))
            .ok_or_else(|| anyhow!("{USAGE}"))
            .and_then(ipc::send),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("y3m: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_hub() -> Result<()> {
    let (command_sender, commands) = async_channel::unbounded();
    ipc::listen(command_sender)?;
    let (audio_sender, audio_events) = async_channel::unbounded();
    let audio = audio::spawn(audio_sender)?;
    let (stt_sender, stt_events) = async_channel::unbounded();
    let recordings = stt::spawn(stt::default_model_path(), stt_sender);

    let services = hub::Services {
        audio,
        audio_events,
        recordings,
        stt_events,
        commands,
    };
    gpui_platform::application().run(move |cx| {
        if let Err(error) = hub::open(services, cx) {
            eprintln!("y3m: {error:#}");
            cx.quit();
        }
    });
    Ok(())
}

fn fetch_model() -> Result<()> {
    let model = stt::default_model_path();
    if model.exists() {
        println!("model already present at {}", model.display());
        return Ok(());
    }
    let directory = model.parent().context("model path has no parent")?;
    fs::create_dir_all(directory)?;
    let partial = model.with_extension("bin.part");
    let status = Command::new("curl")
        .args(["--fail", "--location", "--output"])
        .arg(&partial)
        .arg(MODEL_URL)
        .status()
        .context("run curl")?;
    if !status.success() {
        bail!("download of {MODEL_URL} failed");
    }
    fs::rename(&partial, &model)?;
    println!("model saved to {}", model.display());
    Ok(())
}
