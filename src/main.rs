mod audio;
mod channel;
mod config;
mod dictation;
mod hub;
mod ipc;
mod notify;
mod stt;
mod terminal;
mod tmux;

use std::fs;
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, anyhow, bail};
use gpui::{App, AppContext as _, Entity, QuitMode, WindowHandle};

use crate::config::Config;
use crate::dictation::{Dictation, Services};
use crate::hub::Hub;

const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin";

const USAGE: &str = "\
usage:
  y3m                       start the hub and open its window
  y3m daemon                start the hub in the background, without a window
  y3m show                  open the window of the running hub
  y3m quit                  stop the running hub
  y3m ptt <down|up|toggle>  drive push-to-talk
  y3m channel <tmux|window> send transcripts to a tmux pane, or type them into the focused window
  y3m output <name|auto>   the sink y3m plays through; auto lets WirePlumber pick
  y3m pin <pane-id>         send dictation to one tmux pane, e.g. %12
  y3m unpin                 follow the focused tmux pane again
  y3m view <session>        show a tmux session in the window
  y3m duck <0-100>          playback volume while speaking, in percent
  y3m config                print the config file path and the settings it gives
  y3m fetch-model           download the speech model";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match arguments.as_slice() {
        [] => start(true),
        ["daemon"] => start(false),
        ["fetch-model"] => fetch_model(),
        ["config"] => print_config(),
        _ => ipc::Command::parse(&arguments.join(" "))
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

fn start(show_window: bool) -> Result<()> {
    if show_window && ipc::send(ipc::Command::Show).is_ok() {
        return Ok(());
    }
    // A broken config must not leave push-to-talk dead, so the hub starts on the defaults and
    // says so.
    let (config, config_problem) = match Config::load() {
        Ok(config) => (config, None),
        Err(error) => (
            Config::default(),
            Some(format!("{error:#}; using the defaults")),
        ),
    };
    let (command_sender, commands) = async_channel::unbounded();
    ipc::listen(command_sender)?;
    let (audio_sender, audio_events) = async_channel::unbounded();
    let audio = audio::spawn(audio_sender, config.output.clone())?;
    let (stt_sender, stt_events) = async_channel::unbounded();
    let recordings = stt::spawn(config.model_path(), stt_sender);
    let services = Services {
        audio,
        audio_events,
        recordings,
        stt_events,
    };

    // The hub keeps running with no window open; only `y3m quit` or a signal ends it.
    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            hub::bind_keys(cx);
            let dictation = cx.new(|cx| Dictation::new(services, &config, cx));
            if let Some(problem) = config_problem {
                dictation.update(cx, |dictation, cx| dictation.report_problem(problem, cx));
            }
            cx.spawn(async move |cx| {
                let mut window = None;
                if show_window {
                    cx.update(|cx| route(ipc::Command::Show, &dictation, &mut window, cx));
                }
                while let Ok(command) = commands.recv().await {
                    cx.update(|cx| route(command, &dictation, &mut window, cx));
                }
            })
            .detach();
        });
    Ok(())
}

fn route(
    command: ipc::Command,
    dictation: &Entity<Dictation>,
    window: &mut Option<WindowHandle<Hub>>,
    cx: &mut App,
) {
    match command {
        ipc::Command::Quit => cx.quit(),
        ipc::Command::Show => show_window(dictation, window, cx),
        ipc::Command::View(session) => {
            show_window(dictation, window, cx);
            if let Some(open) = window {
                let _ = open.update(cx, |hub, window, cx| {
                    hub.view_session(&session, window, cx);
                });
            }
        }
        command => dictation.update(cx, |dictation, cx| dictation.handle(command, cx)),
    }
}

fn show_window(
    dictation: &Entity<Dictation>,
    window: &mut Option<WindowHandle<Hub>>,
    cx: &mut App,
) {
    if let Err(error) = hub::show(dictation, window, cx) {
        dictation.update(cx, |dictation, cx| {
            dictation.set_notice(format!("open window: {error:#}"), cx);
        });
    }
}

fn print_config() -> Result<()> {
    let path = Config::path();
    let status = if path.exists() {
        ""
    } else {
        " (not found, using the defaults)"
    };
    println!("# {}{status}", path.display());
    println!("{}", Config::load()?);
    Ok(())
}

fn fetch_model() -> Result<()> {
    let model = Config::load().unwrap_or_default().model_path();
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
