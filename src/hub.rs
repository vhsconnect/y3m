use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use gpui::{
    App, Context, Entity, FontWeight, Hsla, SharedString, Subscription, Task, TitlebarOptions,
    Window, WindowOptions, div, prelude::*, px, rgb,
};
use gpui_libghostty::{TerminalConfiguration, TerminalOptions};

use crate::audio::{AudioCommand, AudioEvent, AudioHandle};
use crate::channel::{self, Channel};
use crate::ipc::Command;
use crate::state;
use crate::stt::{SAMPLE_RATE, SttEvent};
use crate::terminal::Terminal;
use crate::tmux::{self, Pane, Snapshot};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Keeps recording briefly after release so the end of the last word is not cut off.
const RELEASE_TAIL: Duration = Duration::from_millis(150);
const MIN_RECORDING_SAMPLES: usize = SAMPLE_RATE as usize / 4;
const DUCK_PRESETS: [u8; 5] = [0, 10, 25, 50, 100];
const DEFAULT_DUCK_PERCENT: u8 = 25;

const BACKGROUND: u32 = 0x1d2021;
const SURFACE: u32 = 0x282828;
const BORDER: u32 = 0x3c3836;
const TEXT: u32 = 0xebdbb2;
const MUTED: u32 = 0x928374;
const ACCENT: u32 = 0xfabd2f;
const RECORDING: u32 = 0xfb4934;
const BUSY: u32 = 0x83a598;
const READY: u32 = 0xb8bb26;

pub struct Services {
    pub audio: AudioHandle,
    pub audio_events: async_channel::Receiver<AudioEvent>,
    pub recordings: mpsc::Sender<Vec<f32>>,
    pub stt_events: async_channel::Receiver<SttEvent>,
    pub commands: async_channel::Receiver<Command>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Recording,
    Transcribing,
}

enum SttStatus {
    Loading,
    Ready,
    Unavailable(String),
}

enum SinkStatus {
    Starting,
    Active,
    Bypassed,
    Failed(String),
}

enum Destination {
    Pane(String),
    FocusedWindow,
}

struct SessionView {
    session: String,
    terminal: Entity<Terminal>,
}

pub struct Hub {
    snapshot: Snapshot,
    viewed_session: Option<String>,
    views: Vec<SessionView>,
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
    _tasks: Vec<Task<()>>,
    _quit: Subscription,
}

impl Hub {
    pub fn new(services: Services, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let commands = services.commands;
        let tasks = vec![
            forward(cx, services.audio_events, Self::on_audio),
            forward(cx, services.stt_events, Self::on_stt),
            cx.spawn_in(window, async move |this, cx| {
                while let Ok(command) = commands.recv().await {
                    let handled = this.update_in(cx, |hub, window, cx| {
                        hub.on_command(command, window, cx);
                    });
                    if handled.is_err() {
                        break;
                    }
                }
            }),
            cx.spawn(async move |this, cx| {
                loop {
                    let snapshot = cx
                        .background_executor()
                        .spawn(async { tmux::snapshot() })
                        .await;
                    let updated = this.update(cx, |hub, cx| hub.on_snapshot(snapshot, cx));
                    if updated.is_err() {
                        break;
                    }
                    cx.background_executor().timer(POLL_INTERVAL).await;
                }
            }),
        ];
        let quit = cx.on_app_quit(|hub, _| {
            hub.audio.shutdown();
            async {}
        });
        Self {
            snapshot: Snapshot::default(),
            viewed_session: None,
            views: Vec::new(),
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
            _tasks: tasks,
            _quit: quit,
        }
    }

    fn on_snapshot(&mut self, snapshot: anyhow::Result<Snapshot>, cx: &mut Context<Self>) {
        match snapshot {
            Ok(snapshot) => self.snapshot = snapshot,
            Err(error) => {
                self.snapshot = Snapshot::default();
                self.notice = Some(format!("{error:#}"));
            }
        }
        if let Some(pinned) = &self.pinned_pane
            && !self.snapshot.panes.iter().any(|pane| &pane.id == pinned)
        {
            self.pinned_pane = None;
        }
        self.views.retain(|view| view.terminal.read(cx).is_alive());
        if let Some(viewed) = &self.viewed_session
            && !self.views.iter().any(|view| &view.session == viewed)
        {
            self.viewed_session = None;
        }
        cx.notify();
    }

    fn on_command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match (command, self.phase) {
            (Command::PttDown | Command::PttToggle, Phase::Idle) => self.start_recording(cx),
            (Command::PttUp | Command::PttToggle, Phase::Recording) => self.stop_recording(cx),
            (Command::Pin(pane), _) => {
                self.pinned_pane = Some(pane);
                cx.notify();
            }
            (Command::Unpin, _) => {
                self.pinned_pane = None;
                cx.notify();
            }
            (Command::View(session), _) => self.view_session(&session, None, window, cx),
            (Command::Duck(percent), _) => self.set_duck_percent(percent, cx),
            (Command::Channel(channel), _) => self.set_channel(channel, cx),
            _ => {}
        }
    }

    fn start_recording(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        if !matches!(self.stt, SttStatus::Ready) {
            self.notice = Some("speech model is not ready".into());
            return;
        }
        let Some(target) = self.resolve_destination() else {
            self.notice = Some("no tmux pane to send to".into());
            return;
        };
        self.target = Some(target);
        self.notice = None;
        self.phase = Phase::Recording;
        self.audio.send(AudioCommand::Duck(Some(self.duck_level())));
        self.audio.send(AudioCommand::StartCapture);
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        self.phase = Phase::Transcribing;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RELEASE_TAIL).await;
            let _ = this.update(cx, |hub, _| {
                hub.audio.send(AudioCommand::StopCapture);
                hub.audio.send(AudioCommand::Duck(None));
            });
        })
        .detach();
    }

    fn duck_level(&self) -> f32 {
        f32::from(self.duck_percent) / 100.0
    }

    fn set_duck_percent(&mut self, percent: u8, cx: &mut Context<Self>) {
        self.duck_percent = percent;
        if let Err(error) = state::save_duck_percent(percent) {
            self.notice = Some(format!("save ducking level: {error}"));
        }
        if self.phase == Phase::Recording {
            self.audio.send(AudioCommand::Duck(Some(self.duck_level())));
        }
        cx.notify();
    }

    fn set_channel(&mut self, channel: Channel, cx: &mut Context<Self>) {
        self.channel = channel;
        if let Err(error) = state::save_channel(channel) {
            self.notice = Some(format!("save channel: {error}"));
        }
        cx.notify();
    }

    fn resolve_destination(&self) -> Option<Destination> {
        match self.channel {
            Channel::Window => Some(Destination::FocusedWindow),
            Channel::Tmux => self
                .pinned_pane
                .clone()
                .or_else(|| tmux::focused_pane().ok().flatten())
                .or_else(|| self.snapshot.focused_pane.clone())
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
                    self.notice = Some("recording too short".into());
                    self.phase = Phase::Idle;
                } else if self.recordings.send(samples).is_err() {
                    self.notice = Some("speech engine stopped".into());
                    self.phase = Phase::Idle;
                }
            }
        }
        cx.notify();
    }

    fn on_stt(&mut self, event: SttEvent, cx: &mut Context<Self>) {
        match event {
            SttEvent::Ready => self.stt = SttStatus::Ready,
            SttEvent::Unavailable(reason) => self.stt = SttStatus::Unavailable(reason),
            SttEvent::Failed(error) => {
                self.notice = Some(error);
                self.phase = Phase::Idle;
            }
            SttEvent::Transcript(text) => {
                self.phase = Phase::Idle;
                match self.target.take() {
                    Some(destination) if !text.is_empty() => {
                        self.last_transcript = Some(text.clone());
                        self.deliver(destination, text, cx);
                    }
                    _ => self.notice = Some("heard nothing".into()),
                }
            }
        }
        cx.notify();
    }

    fn deliver(&mut self, destination: Destination, text: String, cx: &mut Context<Self>) {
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
            if let Err(error) = sent {
                let _ = this.update(cx, |hub, cx| {
                    hub.notice = Some(format!("{error:#}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn view_session(
        &mut self,
        session: &str,
        window_index: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.views.iter().any(|view| view.session == session) {
            if let Some(index) = window_index {
                self.select_view_window(session.to_owned(), index, cx);
            }
        } else {
            let command = tmux::view_command(session, window_index);
            let mut options = TerminalOptions::new(command, home_directory());
            options.configuration = TerminalConfiguration::UserDefault;
            match Terminal::spawn(options, window, cx) {
                Ok(terminal) => self.views.push(SessionView {
                    session: session.to_owned(),
                    terminal,
                }),
                Err(error) => {
                    self.notice = Some(error);
                    cx.notify();
                    return;
                }
            }
        }
        for view in &self.views {
            let visible = view.session == session;
            view.terminal
                .update(cx, |terminal, _| terminal.set_visible(visible));
        }
        self.viewed_session = Some(session.to_owned());
        cx.notify();
    }

    fn select_view_window(&mut self, session: String, index: u32, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let selected = cx
                .background_executor()
                .spawn(async move { tmux::select_view_window(&session, index) })
                .await;
            if let Err(error) = selected {
                let _ = this.update(cx, |hub, cx| {
                    hub.notice = Some(format!("{error:#}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn toggle_pin(&mut self, pane: &str, cx: &mut Context<Self>) {
        self.pinned_pane = (self.pinned_pane.as_deref() != Some(pane)).then(|| pane.to_owned());
        cx.notify();
    }

    fn current_target(&self) -> Option<&Pane> {
        let id = match self.phase {
            Phase::Idle => self
                .pinned_pane
                .as_ref()
                .or(self.snapshot.focused_pane.as_ref()),
            Phase::Recording | Phase::Transcribing => match self.target.as_ref()? {
                Destination::Pane(pane) => Some(pane),
                Destination::FocusedWindow => None,
            },
        }?;
        self.snapshot.panes.iter().find(|pane| &pane.id == id)
    }

    fn sessions(&self) -> Vec<&str> {
        let mut sessions: Vec<&str> = Vec::new();
        for pane in &self.snapshot.panes {
            if !sessions.contains(&pane.session.as_str()) {
                sessions.push(&pane.session);
            }
        }
        sessions
    }

    fn render_status(&self) -> impl IntoElement {
        let (label, color) = match self.phase {
            Phase::Idle => ("IDLE", MUTED),
            Phase::Recording => ("RECORDING", RECORDING),
            Phase::Transcribing => ("TRANSCRIBING", BUSY),
        };
        let target = match self.channel {
            Channel::Window => "→ focused window".to_owned(),
            Channel::Tmux => self.current_target().map_or_else(
                || "no target pane".to_owned(),
                |pane| {
                    let pinned = if self.pinned_pane.is_some() {
                        " (pinned)"
                    } else {
                        ""
                    };
                    format!("→ {}:{}{pinned}", pane.session, pane.label())
                },
            ),
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size_3().rounded_full().bg(rgb(color)))
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(color))
                            .child(label),
                    ),
            )
            .child(div().text_sm().text_color(rgb(TEXT)).child(target))
    }

    fn render_sessions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let target = self.current_target().map(|pane| pane.id.clone());
        let mut list = div()
            .id("sessions")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .gap_px();
        for (index, session) in self.sessions().into_iter().enumerate() {
            let viewed = self.viewed_session.as_deref() == Some(session);
            let name = session.to_owned();
            list = list.child(
                div()
                    .id(("session", index))
                    .px_2()
                    .py_1()
                    .mt_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(if viewed { ACCENT } else { TEXT }))
                    .when(viewed, |row| row.bg(rgb(SURFACE)))
                    .hover(|row| row.bg(rgb(SURFACE)))
                    .on_click(cx.listener(move |hub, _, window, cx| {
                        hub.view_session(&name, None, window, cx);
                    }))
                    .child(SharedString::from(session.to_owned())),
            );
            for pane in self
                .snapshot
                .panes
                .iter()
                .filter(|pane| pane.session == session)
            {
                let is_target = target.as_deref() == Some(pane.id.as_str());
                let is_pinned = self.pinned_pane.as_deref() == Some(pane.id.as_str());
                let id = pane.id.clone();
                let pane_session = pane.session.clone();
                let window_index = pane.window_index;
                list = list.child(
                    div()
                        .id(SharedString::from(pane.id.clone()))
                        .flex()
                        .items_center()
                        .gap_2()
                        .pl_4()
                        .pr_2()
                        .py_px()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_sm()
                        .text_color(rgb(if is_target { READY } else { MUTED }))
                        .hover(|row| row.bg(rgb(SURFACE)))
                        .on_click(cx.listener(move |hub, _, window, cx| {
                            hub.view_session(&pane_session, Some(window_index), window, cx);
                        }))
                        .child(
                            div()
                                .id("pin")
                                .w_4()
                                .text_color(rgb(match (is_pinned, is_target) {
                                    (true, _) => ACCENT,
                                    (false, true) => READY,
                                    (false, false) => BORDER,
                                }))
                                .hover(|marker| marker.text_color(rgb(ACCENT)))
                                .on_click(cx.listener(move |hub, _, _, cx| {
                                    cx.stop_propagation();
                                    hub.toggle_pin(&id, cx);
                                }))
                                .child(match (is_pinned, is_target) {
                                    (true, _) => "◆",
                                    (false, true) => "●",
                                    (false, false) => "○",
                                }),
                        )
                        .child(SharedString::from(pane.label())),
                );
            }
        }
        list
    }

    fn render_channel_control(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_xs()
            .child(line("send transcripts to".to_owned(), MUTED))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .children(Channel::ALL.into_iter().map(|channel| {
                        let selected = channel == self.channel;
                        div()
                            .id(channel.as_str())
                            .flex_1()
                            .flex()
                            .justify_center()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .border_1()
                            .border_color(rgb(if selected { ACCENT } else { BORDER }))
                            .text_color(rgb(if selected { ACCENT } else { MUTED }))
                            .when(selected, |button| button.bg(rgb(SURFACE)))
                            .hover(|button| button.bg(rgb(SURFACE)))
                            .on_click(cx.listener(move |hub, _, _, cx| {
                                hub.set_channel(channel, cx);
                            }))
                            .child(match channel {
                                Channel::Tmux => "tmux pane",
                                Channel::Window => "focused window",
                            })
                    })),
            )
    }

    fn render_duck_control(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_xs()
            .child(line(
                format!("playback while speaking: {}%", self.duck_percent),
                MUTED,
            ))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .children(DUCK_PRESETS.into_iter().map(|percent| {
                        let selected = percent == self.duck_percent;
                        div()
                            .id(("duck", usize::from(percent)))
                            .flex_1()
                            .flex()
                            .justify_center()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .border_1()
                            .border_color(rgb(if selected { ACCENT } else { BORDER }))
                            .text_color(rgb(if selected { ACCENT } else { MUTED }))
                            .when(selected, |button| button.bg(rgb(SURFACE)))
                            .hover(|button| button.bg(rgb(SURFACE)))
                            .on_click(cx.listener(move |hub, _, _, cx| {
                                hub.set_duck_percent(percent, cx);
                            }))
                            .child(match percent {
                                0 => "mute".to_owned(),
                                100 => "full".to_owned(),
                                _ => format!("{percent}%"),
                            })
                    })),
            )
    }

    fn render_footer(&self) -> impl IntoElement {
        let stt = match &self.stt {
            SttStatus::Loading => ("speech: loading model".to_owned(), MUTED),
            SttStatus::Ready => ("speech: ready".to_owned(), READY),
            SttStatus::Unavailable(reason) => (format!("speech: {reason}"), RECORDING),
        };
        let sink = match &self.sink {
            SinkStatus::Starting => ("ducking: starting".to_owned(), MUTED),
            SinkStatus::Active => ("ducking: active".to_owned(), READY),
            SinkStatus::Bypassed => (
                "ducking: bypassed (default output changed)".to_owned(),
                ACCENT,
            ),
            SinkStatus::Failed(error) => (format!("ducking: {error}"), RECORDING),
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_xs()
            .children(self.last_transcript.as_ref().map(|text| {
                div()
                    .text_sm()
                    .text_color(rgb(TEXT))
                    .child(SharedString::from(format!("“{text}”")))
            }))
            .children(
                self.notice
                    .as_ref()
                    .map(|notice| line(notice.clone(), ACCENT)),
            )
            .child(line(stt.0, stt.1))
            .child(line(sink.0, sink.1))
    }
}

impl Render for Hub {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let terminal = self
            .viewed_session
            .as_ref()
            .and_then(|viewed| self.views.iter().find(|view| &view.session == viewed))
            .map(|view| view.terminal.clone());
        div()
            .size_full()
            .flex()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .w(px(280.))
                    .flex_none()
                    .h_full()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(rgb(BORDER))
                    .child(self.render_status())
                    .child(self.render_sessions(cx))
                    .child(self.render_channel_control(cx))
                    .child(self.render_duck_control(cx))
                    .child(self.render_footer()),
            )
            .child(match terminal {
                Some(terminal) => div().flex_1().min_w_0().h_full().child(terminal),
                None => div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(MUTED))
                    .child("Click a session or pane to watch it here. Click the marker beside a pane to pin dictation to it."),
            })
    }
}

fn forward<E: 'static>(
    cx: &mut Context<Hub>,
    events: async_channel::Receiver<E>,
    handle: fn(&mut Hub, E, &mut Context<Hub>),
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        while let Ok(event) = events.recv().await {
            if this.update(cx, |hub, cx| handle(hub, event, cx)).is_err() {
                break;
            }
        }
    })
}

fn line(text: String, color: u32) -> impl IntoElement {
    div()
        .text_color(Hsla::from(rgb(color)))
        .child(SharedString::from(text))
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn open(services: Services, cx: &mut App) -> anyhow::Result<()> {
    let options = WindowOptions {
        app_id: Some("y3m".into()),
        titlebar: Some(TitlebarOptions {
            title: Some("y3m".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    cx.open_window(options, |window, cx| {
        cx.new(|cx| Hub::new(services, window, cx))
    })?;
    cx.on_window_closed(|cx, _| cx.quit()).detach();
    cx.activate(true);
    Ok(())
}
