use std::sync::mpsc;
use std::time::Duration;

use gpui::{Context, Subscription, Task};

use crate::audio::{AudioCommand, AudioEvent, AudioHandle};
use crate::channel::{self, Channel};
use crate::ipc::Command;
use crate::notify::Notifier;
use crate::state;
use crate::stt::{SAMPLE_RATE, SttEvent};
use crate::tmux;

/// Keeps recording briefly after release so the end of the last word is not cut off.
const RELEASE_TAIL: Duration = Duration::from_millis(150);
const MIN_RECORDING_SAMPLES: usize = SAMPLE_RATE as usize / 4;
const DEFAULT_DUCK_PERCENT: u8 = 25;
/// Long enough to outlast any recording; the next notification replaces it.
const RECORDING_NOTICE: Duration = Duration::from_secs(300);
const TRANSCRIBING_NOTICE: Duration = Duration::from_secs(30);
const RESULT_NOTICE: Duration = Duration::from_secs(3);
const PROBLEM_NOTICE: Duration = Duration::from_secs(4);

pub struct Services {
    pub audio: AudioHandle,
    pub audio_events: async_channel::Receiver<AudioEvent>,
    pub recordings: mpsc::Sender<Vec<f32>>,
    pub stt_events: async_channel::Receiver<SttEvent>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Recording,
    Transcribing,
}

pub enum SttStatus {
    Loading,
    Ready,
    Unavailable(String),
}

pub enum SinkStatus {
    Starting,
    Active,
    Bypassed,
    Failed(String),
}

enum Destination {
    Pane(String),
    FocusedWindow,
}

/// The push-to-talk state machine. It lives for the whole process, whether or not a window
/// is open.
pub struct Dictation {
    pinned_pane: Option<String>,
    /// Playback volume while recording, in percent of full.
    duck_percent: u8,
    channel: Channel,
    phase: Phase,
    /// Resolved when push-to-talk was pressed; the transcript goes there.
    target: Option<Destination>,
    last_transcript: Option<String>,
    notice: Option<String>,
    stt: SttStatus,
    sink: SinkStatus,
    audio: AudioHandle,
    recordings: mpsc::Sender<Vec<f32>>,
    notifier: Notifier,
    _tasks: Vec<Task<()>>,
    _quit: Subscription,
}

impl Dictation {
    pub fn new(services: Services, cx: &mut Context<Self>) -> Self {
        let tasks = vec![
            forward(cx, services.audio_events, Self::on_audio),
            forward(cx, services.stt_events, Self::on_stt),
        ];
        let quit = cx.on_app_quit(|dictation, _| {
            dictation.audio.shutdown();
            async {}
        });
        Self {
            pinned_pane: None,
            duck_percent: state::load_duck_percent().unwrap_or(DEFAULT_DUCK_PERCENT),
            channel: state::load_channel().unwrap_or_default(),
            phase: Phase::Idle,
            target: None,
            last_transcript: None,
            notice: None,
            stt: SttStatus::Loading,
            sink: SinkStatus::Starting,
            audio: services.audio,
            recordings: services.recordings,
            notifier: Notifier::spawn(),
            _tasks: tasks,
            _quit: quit,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn channel(&self) -> Channel {
        self.channel
    }

    pub fn duck_percent(&self) -> u8 {
        self.duck_percent
    }

    pub fn pinned_pane(&self) -> Option<&str> {
        self.pinned_pane.as_deref()
    }

    /// The pane the recording in progress will be sent to, if it goes to a pane.
    pub fn target_pane(&self) -> Option<&str> {
        match self.target.as_ref()? {
            Destination::Pane(pane) => Some(pane),
            Destination::FocusedWindow => None,
        }
    }

    pub fn last_transcript(&self) -> Option<&str> {
        self.last_transcript.as_deref()
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn stt(&self) -> &SttStatus {
        &self.stt
    }

    pub fn sink(&self) -> &SinkStatus {
        &self.sink
    }

    /// Handles the commands that need no window; the rest are ignored.
    pub fn handle(&mut self, command: Command, cx: &mut Context<Self>) {
        match (command, self.phase) {
            (Command::PttDown | Command::PttToggle, Phase::Idle) => self.start_recording(cx),
            (Command::PttUp | Command::PttToggle, Phase::Recording) => self.stop_recording(cx),
            (Command::Pin(pane), _) => self.set_pinned_pane(Some(pane), cx),
            (Command::Unpin, _) => self.set_pinned_pane(None, cx),
            (Command::Duck(percent), _) => self.set_duck_percent(percent, cx),
            (Command::Channel(channel), _) => self.set_channel(channel, cx),
            _ => {}
        }
    }

    pub fn set_pinned_pane(&mut self, pane: Option<String>, cx: &mut Context<Self>) {
        self.pinned_pane = pane;
        cx.notify();
    }

    pub fn toggle_pin(&mut self, pane: &str, cx: &mut Context<Self>) {
        let pinned = (self.pinned_pane.as_deref() != Some(pane)).then(|| pane.to_owned());
        self.set_pinned_pane(pinned, cx);
    }

    pub fn set_duck_percent(&mut self, percent: u8, cx: &mut Context<Self>) {
        self.duck_percent = percent;
        if let Err(error) = state::save_duck_percent(percent) {
            self.notice = Some(format!("save ducking level: {error}"));
        }
        if self.phase == Phase::Recording {
            self.audio.send(AudioCommand::Duck(Some(self.duck_level())));
        }
        cx.notify();
    }

    pub fn set_channel(&mut self, channel: Channel, cx: &mut Context<Self>) {
        self.channel = channel;
        if let Err(error) = state::save_channel(channel) {
            self.notice = Some(format!("save channel: {error}"));
        }
        cx.notify();
    }

    pub fn set_notice(&mut self, notice: String, cx: &mut Context<Self>) {
        self.notice = Some(notice);
        cx.notify();
    }

    /// Ends the push-to-talk cycle with a problem the user should see.
    fn fail(&mut self, problem: impl Into<String>) {
        let problem = problem.into();
        self.notifier.show("y3m", &problem, PROBLEM_NOTICE);
        self.notice = Some(problem);
        self.phase = Phase::Idle;
    }

    fn start_recording(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        if !matches!(self.stt, SttStatus::Ready) {
            return self.fail("speech model is not ready");
        }
        let Some(target) = self.resolve_destination() else {
            return self.fail("no tmux pane to send to");
        };
        let destination = match &target {
            Destination::Pane(pane) => format!("tmux pane {pane}"),
            Destination::FocusedWindow => "focused window".to_owned(),
        };
        self.notifier
            .show("Recording", &format!("→ {destination}"), RECORDING_NOTICE);
        self.target = Some(target);
        self.notice = None;
        self.phase = Phase::Recording;
        self.audio.send(AudioCommand::Duck(Some(self.duck_level())));
        self.audio.send(AudioCommand::StartCapture);
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        self.phase = Phase::Transcribing;
        self.notifier.show("Transcribing…", "", TRANSCRIBING_NOTICE);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RELEASE_TAIL).await;
            let _ = this.update(cx, |dictation, _| {
                dictation.audio.send(AudioCommand::StopCapture);
                dictation.audio.send(AudioCommand::Duck(None));
            });
        })
        .detach();
    }

    fn duck_level(&self) -> f32 {
        f32::from(self.duck_percent) / 100.0
    }

    fn resolve_destination(&self) -> Option<Destination> {
        match self.channel {
            Channel::Window => Some(Destination::FocusedWindow),
            Channel::Tmux => self
                .pinned_pane
                .clone()
                .or_else(|| tmux::focused_pane().ok().flatten())
                .map(Destination::Pane),
        }
    }

    fn on_audio(&mut self, event: AudioEvent, cx: &mut Context<Self>) {
        match event {
            AudioEvent::SinkReady => self.sink = SinkStatus::Active,
            AudioEvent::Bypassed => self.sink = SinkStatus::Bypassed,
            AudioEvent::Failed(error) => self.sink = SinkStatus::Failed(error),
            AudioEvent::Captured(samples) => {
                if self.phase != Phase::Transcribing {
                    return;
                }
                if samples.len() < MIN_RECORDING_SAMPLES {
                    self.fail("recording too short");
                } else if self.recordings.send(samples).is_err() {
                    self.fail("speech engine stopped");
                }
            }
        }
        cx.notify();
    }

    fn on_stt(&mut self, event: SttEvent, cx: &mut Context<Self>) {
        match event {
            SttEvent::Ready => self.stt = SttStatus::Ready,
            SttEvent::Unavailable(reason) => self.stt = SttStatus::Unavailable(reason),
            SttEvent::Failed(error) => self.fail(error),
            SttEvent::Transcript(text) => match self.target.take() {
                Some(destination) if !text.is_empty() => {
                    self.phase = Phase::Idle;
                    self.last_transcript = Some(text.clone());
                    self.deliver(destination, text, cx);
                }
                _ => self.fail("heard nothing"),
            },
        }
        cx.notify();
    }

    fn deliver(&mut self, destination: Destination, text: String, cx: &mut Context<Self>) {
        let summary = match destination {
            Destination::Pane(_) => "Sent to pane",
            Destination::FocusedWindow => "Typed",
        };
        let transcript = text.clone();
        cx.spawn(async move |this, cx| {
            let sent = cx
                .background_executor()
                .spawn(async move {
                    match destination {
                        Destination::Pane(pane) => tmux::send_text(&pane, &text, true),
                        // The trailing space keeps consecutive utterances apart.
                        Destination::FocusedWindow => {
                            channel::type_into_focused_window(&format!("{text} "))
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |dictation, cx| {
                match sent {
                    Ok(()) => dictation.notifier.show(summary, &transcript, RESULT_NOTICE),
                    Err(error) => dictation.fail(format!("{error:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn forward<E: 'static>(
    cx: &mut Context<Dictation>,
    events: async_channel::Receiver<E>,
    handle: fn(&mut Dictation, E, &mut Context<Dictation>),
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        while let Ok(event) = events.recv().await {
            let handled = this.update(cx, |dictation, cx| handle(dictation, event, cx));
            if handled.is_err() {
                break;
            }
        }
    })
}
