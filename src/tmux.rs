use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

const HUB_CLIENT_FLAG: &str = "ignore-size";
const VIEW_SESSION_PREFIX: &str = "y3m-view-";
const SUBMIT_DELAY: Duration = Duration::from_millis(80);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pane {
    /// tmux's stable pane id, e.g. `%12`.
    pub id: String,
    pub session: String,
    pub window_index: u32,
    pub pane_index: u32,
    pub command: String,
    pub window_name: String,
}

impl Pane {
    pub fn label(&self) -> String {
        format!("{}.{} {}", self.window_index, self.pane_index, self.command)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub panes: Vec<Pane>,
    /// Active pane of the most recently used client that is not a hub view.
    pub focused_pane: Option<String>,
}

pub fn snapshot() -> Result<Snapshot> {
    Ok(Snapshot {
        panes: parse_panes(&tmux(&[
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\t#{session_name}\t#{window_index}\t#{pane_index}\t#{pane_current_command}\t#{window_name}",
        ])?),
        focused_pane: focused_pane()?,
    })
}

pub fn focused_pane() -> Result<Option<String>> {
    Ok(parse_focused_pane(&tmux(&[
        "list-clients",
        "-F",
        "#{client_activity}\t#{client_flags}\t#{pane_id}",
    ])?))
}

pub fn send_text(pane: &str, text: &str, submit: bool) -> Result<()> {
    tmux(&["send-keys", "-t", pane, "-l", "--", text])?;
    if submit {
        // TUIs such as Claude Code treat text and Enter arriving in one read as a paste.
        thread::sleep(SUBMIT_DELAY);
        tmux(&["send-keys", "-t", pane, "Enter"])?;
    }
    Ok(())
}

/// Shell command for a hub view of `session`.
///
/// The view is a grouped session: it shares the windows of `session` but has its own current
/// window, so switching windows in the hub leaves the user's own clients alone. `ignore-size`
/// keeps the view from resizing those windows and marks the client for [`focused_pane`].
pub fn view_command(session: &str, window: Option<u32>) -> String {
    let select_window = window
        .map(|index| format!(r" \; select-window -t :{index}"))
        .unwrap_or_default();
    format!(
        r"env -u TMUX tmux new-session -A -f {HUB_CLIENT_FLAG} -s {} -t {} \; set-option destroy-unattached on{select_window}",
        shell_quote(&view_session(session)),
        shell_quote(session),
    )
}

pub fn select_view_window(session: &str, window: u32) -> Result<()> {
    let target = format!("={}:{window}", view_session(session));
    tmux(&["select-window", "-t", &target]).map(drop)
}

fn view_session(session: &str) -> String {
    format!("{VIEW_SESSION_PREFIX}{session}")
}

fn tmux(args: &[&str]) -> Result<String> {
    let output = Command::new("tmux")
        .args(args)
        .output()
        .context("run tmux")?;
    if !output.status.success() {
        bail!(
            "tmux {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_panes(output: &str) -> Vec<Pane> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some(Pane {
                id: fields.next()?.to_owned(),
                session: fields
                    .next()
                    .filter(|session| !session.starts_with(VIEW_SESSION_PREFIX))?
                    .to_owned(),
                window_index: fields.next()?.parse().ok()?,
                pane_index: fields.next()?.parse().ok()?,
                command: fields.next()?.to_owned(),
                window_name: fields.next()?.to_owned(),
            })
        })
        .collect()
}

fn parse_focused_pane(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let activity: u64 = fields.next()?.parse().ok()?;
            let flags = fields.next()?;
            let pane = fields.next()?;
            let is_hub_view = flags.split(',').any(|flag| flag == HUB_CLIENT_FLAG);
            (!is_hub_view && !pane.is_empty()).then(|| (activity, pane.to_owned()))
        })
        .max_by_key(|(activity, _)| *activity)
        .map(|(_, pane)| pane)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_panes() {
        let panes = parse_panes("%7\tmain\t2\t1\tclaude\tagents\n%9\tmy session\t10\t3\tzsh\t\n");

        assert_eq!(
            panes,
            vec![
                Pane {
                    id: "%7".into(),
                    session: "main".into(),
                    window_index: 2,
                    pane_index: 1,
                    command: "claude".into(),
                    window_name: "agents".into(),
                },
                Pane {
                    id: "%9".into(),
                    session: "my session".into(),
                    window_index: 10,
                    pane_index: 3,
                    command: "zsh".into(),
                    window_name: String::new(),
                },
            ]
        );
    }

    #[test]
    fn skips_malformed_pane_lines() {
        assert_eq!(parse_panes("garbage\n%1\ts\tx\t1\tzsh\tw\n"), vec![]);
    }

    #[test]
    fn focused_pane_is_the_most_recently_active_client() {
        let output =
            "100\tattached,UTF-8\t%1\n300\tattached,focused,UTF-8\t%2\n200\tattached\t%3\n";

        assert_eq!(parse_focused_pane(output), Some("%2".into()));
    }

    #[test]
    fn focused_pane_ignores_hub_views() {
        let output = "100\tattached,UTF-8\t%1\n900\tattached,ignore-size,UTF-8\t%2\n";

        assert_eq!(parse_focused_pane(output), Some("%1".into()));
    }

    #[test]
    fn focused_pane_is_none_without_clients() {
        assert_eq!(parse_focused_pane(""), None);
    }

    #[test]
    fn panes_of_hub_view_sessions_are_hidden() {
        let panes = parse_panes("%1\tmain\t1\t1\tzsh\tw\n%1\ty3m-view-main\t1\t1\tzsh\tw\n");

        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].session, "main");
    }

    #[test]
    fn view_command_groups_with_the_quoted_session() {
        assert_eq!(
            view_command("it's mine", None),
            r"env -u TMUX tmux new-session -A -f ignore-size -s 'y3m-view-it'\''s mine' -t 'it'\''s mine' \; set-option destroy-unattached on"
        );
    }

    #[test]
    fn view_command_can_open_on_a_window() {
        assert_eq!(
            view_command("main", Some(7)),
            r"env -u TMUX tmux new-session -A -f ignore-size -s 'y3m-view-main' -t 'main' \; set-option destroy-unattached on \; select-window -t :7"
        );
    }
}
