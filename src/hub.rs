use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, Context, Div, ElementId, Entity, FocusHandle, FontWeight, Hsla, KeyBinding, SharedString,
    Stateful, Subscription, Task, TitlebarOptions, Window, WindowHandle, WindowOptions, actions,
    div, prelude::*, px, rgb,
};
use gpui_libghostty::{TerminalConfiguration, TerminalOptions};

use crate::channel::Channel;
use crate::dictation::{Dictation, Phase, SinkStatus, SttStatus};
use crate::terminal::Terminal;
use crate::tmux::{self, Pane, Snapshot};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const DUCK_PRESETS: [u8; 5] = [0, 10, 25, 50, 100];

const BACKGROUND: u32 = 0x1d2021;
const SURFACE: u32 = 0x282828;
const BORDER: u32 = 0x3c3836;
const TEXT: u32 = 0xebdbb2;
const MUTED: u32 = 0x928374;
const ACCENT: u32 = 0xfabd2f;
const RECORDING: u32 = 0xfb4934;
const BUSY: u32 = 0x83a598;
const READY: u32 = 0xb8bb26;

const KEY_CONTEXT: &str = "Hub";

actions!(hub, [PreviousSession, NextSession, PreviousPane, NextPane]);

/// Bindings that reach the hub even while an embedded terminal has focus.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-h", PreviousSession, Some(KEY_CONTEXT)),
        KeyBinding::new("ctrl-l", NextSession, Some(KEY_CONTEXT)),
        KeyBinding::new("ctrl-k", PreviousPane, Some(KEY_CONTEXT)),
        KeyBinding::new("ctrl-j", NextPane, Some(KEY_CONTEXT)),
    ]);
}

struct SessionView {
    session: String,
    terminal: Entity<Terminal>,
}

/// The window: a view onto [`Dictation`] plus the tmux sessions being watched.
pub struct Hub {
    dictation: Entity<Dictation>,
    snapshot: Snapshot,
    viewed_session: Option<String>,
    /// The pane last picked in the viewed session, by click or by keyboard.
    viewed_pane: Option<String>,
    views: Vec<SessionView>,
    focus: FocusHandle,
    _poll: Task<()>,
    _dictation_changed: Subscription,
}

/// Opens the hub window, or brings it forward when `window` still refers to an open one.
pub fn show(
    dictation: &Entity<Dictation>,
    window: &mut Option<WindowHandle<Hub>>,
    cx: &mut App,
) -> anyhow::Result<()> {
    let already_open = window.is_some_and(|open| {
        open.update(cx, |_, window, _| window.activate_window())
            .is_ok()
    });
    if !already_open {
        let options = WindowOptions {
            app_id: Some("y3m".into()),
            titlebar: Some(TitlebarOptions {
                title: Some("y3m".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let dictation = dictation.clone();
        *window = Some(cx.open_window(options, |window, cx| {
            cx.new(|cx| Hub::new(dictation, window, cx))
        })?);
        cx.activate(true);
    }
    Ok(())
}

impl Hub {
    fn new(dictation: Entity<Dictation>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                let snapshot = cx
                    .background_executor()
                    .spawn(async { tmux::snapshot() })
                    .await;
                let updated =
                    this.update_in(cx, |hub, window, cx| hub.on_snapshot(snapshot, window, cx));
                if updated.is_err() {
                    break;
                }
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        });
        let dictation_changed = cx.observe(&dictation, |_, _, cx| cx.notify());
        Self {
            dictation,
            snapshot: Snapshot::default(),
            viewed_session: None,
            viewed_pane: None,
            views: Vec::new(),
            focus,
            _poll: poll,
            _dictation_changed: dictation_changed,
        }
    }

    fn on_snapshot(
        &mut self,
        snapshot: anyhow::Result<Snapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match snapshot {
            Ok(snapshot) => self.snapshot = snapshot,
            Err(error) => {
                self.snapshot = Snapshot::default();
                self.report(format!("{error:#}"), cx);
            }
        }
        let pinned_pane_is_gone = self
            .dictation
            .read(cx)
            .pinned_pane()
            .is_some_and(|pinned| !self.snapshot.panes.iter().any(|pane| pane.id == pinned));
        if pinned_pane_is_gone {
            self.dictation
                .update(cx, |dictation, cx| dictation.set_pinned_pane(None, cx));
        }
        self.views.retain(|view| view.terminal.read(cx).is_alive());
        if let Some(viewed) = &self.viewed_session
            && !self.views.iter().any(|view| &view.session == viewed)
        {
            self.viewed_session = None;
            self.focus.focus(window, cx);
        }
        if let Some(viewed) = &self.viewed_pane
            && !self.snapshot.panes.iter().any(|pane| &pane.id == viewed)
        {
            self.viewed_pane = None;
        }
        cx.notify();
    }

    fn report(&mut self, notice: String, cx: &mut Context<Self>) {
        self.dictation
            .update(cx, |dictation, cx| dictation.set_notice(notice, cx));
    }

    pub fn view_session(&mut self, session: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.show_view(session, None, window, cx);
    }

    fn view_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let session = pane.session.clone();
        self.show_view(&session, Some(pane), window, cx);
    }

    fn show_view(
        &mut self,
        session: &str,
        pane: Option<Pane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let window_index = pane.as_ref().map(|pane| pane.window_index);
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
                    self.report(error, cx);
                    return;
                }
            }
        }
        for view in &self.views {
            let visible = view.session == session;
            view.terminal.update(cx, |terminal, cx| {
                if visible {
                    terminal.focus(window, cx);
                } else {
                    terminal.set_visible(false);
                }
            });
        }
        self.viewed_session = Some(session.to_owned());
        self.viewed_pane = pane.map(|pane| pane.id);
        cx.notify();
    }

    fn step_session(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let sessions = self.sessions();
        let current = self
            .viewed_session
            .as_deref()
            .and_then(|viewed| sessions.iter().position(|session| *session == viewed));
        let Some(index) = cycle(sessions.len(), current, forward) else {
            return;
        };
        let session = sessions[index].to_owned();
        self.view_session(&session, window, cx);
    }

    fn step_pane(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.viewed_session.as_deref() else {
            return;
        };
        let panes: Vec<&Pane> = self
            .snapshot
            .panes
            .iter()
            .filter(|pane| pane.session == session)
            .collect();
        let current = self
            .viewed_pane
            .as_deref()
            .and_then(|viewed| panes.iter().position(|pane| pane.id == viewed));
        let Some(index) = cycle(panes.len(), current, forward) else {
            return;
        };
        let pane = panes[index].clone();
        self.view_pane(pane, window, cx);
    }

    fn select_view_window(&mut self, session: String, index: u32, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let selected = cx
                .background_executor()
                .spawn(async move { tmux::select_view_window(&session, index) })
                .await;
            if let Err(error) = selected {
                let _ = this.update(cx, |hub, cx| hub.report(format!("{error:#}"), cx));
            }
        })
        .detach();
    }

    fn current_target(&self, dictation: &Dictation) -> Option<&Pane> {
        let id = match dictation.phase() {
            Phase::Idle => dictation
                .pinned_pane()
                .or(self.snapshot.focused_pane.as_deref()),
            Phase::Recording | Phase::Transcribing => dictation.target_pane(),
        }?;
        self.snapshot.panes.iter().find(|pane| pane.id == id)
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

    fn render_status(&self, dictation: &Dictation) -> impl IntoElement {
        let (label, color) = match dictation.phase() {
            Phase::Idle => ("IDLE", MUTED),
            Phase::Recording => ("RECORDING", RECORDING),
            Phase::Transcribing => ("TRANSCRIBING", BUSY),
        };
        let target = match dictation.channel() {
            Channel::Window => "→ focused window".to_owned(),
            Channel::Tmux => self.current_target(dictation).map_or_else(
                || "no target pane".to_owned(),
                |pane| {
                    let pinned = if dictation.pinned_pane().is_some() {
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

    fn render_sessions(&self, dictation: &Dictation, cx: &Context<Self>) -> impl IntoElement {
        let target = self.current_target(dictation).map(|pane| pane.id.as_str());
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
                        hub.view_session(&name, window, cx);
                    }))
                    .child(SharedString::from(session.to_owned())),
            );
            for pane in self
                .snapshot
                .panes
                .iter()
                .filter(|pane| pane.session == session)
            {
                let is_target = target == Some(pane.id.as_str());
                let is_pinned = dictation.pinned_pane() == Some(pane.id.as_str());
                let is_viewed = self.viewed_pane.as_deref() == Some(pane.id.as_str());
                let id = pane.id.clone();
                let clicked = pane.clone();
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
                        .when(is_viewed, |row| row.bg(rgb(SURFACE)))
                        .hover(|row| row.bg(rgb(SURFACE)))
                        .on_click(cx.listener(move |hub, _, window, cx| {
                            hub.view_pane(clicked.clone(), window, cx);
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
                                    hub.dictation
                                        .update(cx, |dictation, cx| dictation.toggle_pin(&id, cx));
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

    fn render_channel_control(
        &self,
        dictation: &Dictation,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let buttons = Channel::ALL.into_iter().map(|channel| {
            choice(
                channel.as_str(),
                match channel {
                    Channel::Tmux => "tmux pane",
                    Channel::Window => "focused window",
                },
                channel == dictation.channel(),
            )
            .on_click(cx.listener(move |hub, _, _, cx| {
                hub.dictation
                    .update(cx, |dictation, cx| dictation.set_channel(channel, cx));
            }))
        });
        control("send transcripts to".to_owned(), buttons)
    }

    fn render_duck_control(&self, dictation: &Dictation, cx: &Context<Self>) -> impl IntoElement {
        let buttons = DUCK_PRESETS.into_iter().map(|percent| {
            choice(
                ("duck", usize::from(percent)),
                match percent {
                    0 => "mute".to_owned(),
                    100 => "full".to_owned(),
                    _ => format!("{percent}%"),
                },
                percent == dictation.duck_percent(),
            )
            .on_click(cx.listener(move |hub, _, _, cx| {
                hub.dictation
                    .update(cx, |dictation, cx| dictation.set_duck_percent(percent, cx));
            }))
        });
        control(
            format!("playback while speaking: {}%", dictation.duck_percent()),
            buttons,
        )
    }

    /// A dropdown over the sinks: the current choice, and beneath it the choices when expanded.
    fn render_output_control(&self, dictation: &Dictation, cx: &Context<Self>) -> impl IntoElement {
        let chosen = self.output_description(dictation, dictation.output());
        let toggle = choice(
            "output",
            format!(
                "{chosen}  {}",
                if dictation.outputs_open() {
                    "▴"
                } else {
                    "▾"
                }
            ),
            dictation.outputs_open(),
        )
        .on_click(cx.listener(|hub, _, _, cx| {
            hub.dictation
                .update(cx, |dictation, cx| dictation.toggle_outputs(cx));
        }));
        let mut control = control("playback goes to".to_owned(), [toggle]);
        if dictation.outputs_open() {
            let automatic = option(
                ("output", usize::MAX),
                "automatic (WirePlumber picks)",
                dictation.output().is_none(),
            )
            .on_click(cx.listener(|hub, _, _, cx| {
                hub.dictation
                    .update(cx, |dictation, cx| dictation.set_output(None, cx));
            }));
            let sinks = dictation
                .outputs()
                .iter()
                .enumerate()
                .map(|(index, output)| {
                    let name = output.name.clone();
                    option(
                        ("output", index),
                        SharedString::from(output.description.clone()),
                        dictation.output() == Some(output.name.as_str()),
                    )
                    .on_click(cx.listener(move |hub, _, _, cx| {
                        hub.dictation
                            .update(cx, |dictation, cx| dictation.set_output(Some(&name), cx));
                    }))
                });
            control = control.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(automatic)
                    .children(sinks),
            );
        }
        control
    }

    /// The mixer name of the sink `name`, when it is one of the listed sinks.
    fn output_description(&self, dictation: &Dictation, name: Option<&str>) -> String {
        name.and_then(|name| {
            dictation
                .outputs()
                .iter()
                .find(|output| output.name == name)
        })
        .map_or_else(
            || "automatic".to_owned(),
            |output| output.description.clone(),
        )
    }

    fn render_footer(&self, dictation: &Dictation) -> impl IntoElement {
        let stt = match dictation.stt() {
            SttStatus::Loading => ("speech: loading model".to_owned(), MUTED),
            SttStatus::Ready => ("speech: ready".to_owned(), READY),
            SttStatus::Unavailable(reason) => (format!("speech: {reason}"), RECORDING),
        };
        let sink = match dictation.sink() {
            SinkStatus::Starting => ("ducking: starting".to_owned(), MUTED),
            SinkStatus::Active => ("ducking: active".to_owned(), READY),
            SinkStatus::Bypassed => (
                "ducking: bypassed (default output changed)".to_owned(),
                ACCENT,
            ),
            SinkStatus::Failed(error) => (format!("ducking: {error}"), RECORDING),
        };
        // The chosen sink is only in effect once the stream is linked to it.
        let chosen = self.output_description(dictation, dictation.output());
        let output = match (dictation.output().is_none(), dictation.output_linked()) {
            (false, Some(linked)) if linked == chosen => (format!("output: {linked}"), READY),
            (false, Some(linked)) => (format!("output: {chosen} (→ {linked})"), ACCENT),
            (true, Some(linked)) => (format!("output: automatic → {linked}"), MUTED),
            (false, None) => (format!("output: {chosen} (not linked)"), MUTED),
            (true, None) => ("output: automatic, not linked".to_owned(), MUTED),
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_xs()
            .children(dictation.last_transcript().map(|text| {
                div()
                    .text_sm()
                    .text_color(rgb(TEXT))
                    .child(SharedString::from(format!("“{text}”")))
            }))
            .children(
                dictation
                    .notice()
                    .map(|notice| line(notice.to_owned(), ACCENT)),
            )
            .child(line(stt.0, stt.1))
            .child(line(sink.0, sink.1))
            .child(line(output.0, output.1))
    }
}

impl Render for Hub {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let terminal = self
            .viewed_session
            .as_ref()
            .and_then(|viewed| self.views.iter().find(|view| &view.session == viewed))
            .map(|view| view.terminal.clone());
        let dictation = self.dictation.read(cx);
        div()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|hub, _: &PreviousSession, window, cx| {
                hub.step_session(false, window, cx);
            }))
            .on_action(cx.listener(|hub, _: &NextSession, window, cx| {
                hub.step_session(true, window, cx);
            }))
            .on_action(cx.listener(|hub, _: &PreviousPane, window, cx| {
                hub.step_pane(false, window, cx);
            }))
            .on_action(cx.listener(|hub, _: &NextPane, window, cx| {
                hub.step_pane(true, window, cx);
            }))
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
                    .child(self.render_status(dictation))
                    .child(self.render_sessions(dictation, cx))
                    .child(self.render_channel_control(dictation, cx))
                    .child(self.render_duck_control(dictation, cx))
                    .child(self.render_output_control(dictation, cx))
                    .child(self.render_footer(dictation)),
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
                    .child(
                        div()
                            .max_w(px(480.))
                            .text_center()
                            .child("Click a session or pane to watch it here, or step through them with Ctrl+H/L and Ctrl+J/K. Click the marker beside a pane to pin dictation to it."),
                    ),
            })
    }
}

fn control(label: String, buttons: impl IntoIterator<Item = impl IntoElement>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_t_1()
        .border_color(rgb(BORDER))
        .text_xs()
        .child(line(label, MUTED))
        .child(div().flex().gap_1().children(buttons))
}

/// One row of an expanded dropdown.
fn option(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .px_2()
        .py_1()
        .rounded_sm()
        .cursor_pointer()
        .border_1()
        .border_color(rgb(if selected { ACCENT } else { BORDER }))
        .text_color(rgb(if selected { ACCENT } else { MUTED }))
        .when(selected, |row| row.bg(rgb(SURFACE)))
        .hover(|row| row.bg(rgb(SURFACE)))
        .child(label.into())
}

fn choice(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
) -> Stateful<Div> {
    div()
        .id(id)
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
        .child(label.into())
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

/// The position one step forward or back from `current` in a list of `len`, wrapping at the ends.
/// With no current position, forward starts at the first item and back at the last.
fn cycle(len: usize, current: Option<usize>, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (current, forward) {
        (Some(index), true) => (index + 1) % len,
        (Some(index), false) => (index + len - 1) % len,
        (None, true) => 0,
        (None, false) => len - 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_steps_forward_and_back() {
        assert_eq!(cycle(3, Some(0), true), Some(1));
        assert_eq!(cycle(3, Some(1), false), Some(0));
    }

    #[test]
    fn cycle_wraps_at_both_ends() {
        assert_eq!(cycle(3, Some(2), true), Some(0));
        assert_eq!(cycle(3, Some(0), false), Some(2));
    }

    #[test]
    fn cycle_without_a_position_starts_at_the_matching_end() {
        assert_eq!(cycle(3, None, true), Some(0));
        assert_eq!(cycle(3, None, false), Some(2));
    }

    #[test]
    fn cycle_over_nothing_goes_nowhere() {
        assert_eq!(cycle(0, None, true), None);
        assert_eq!(cycle(0, Some(0), false), None);
    }
}
