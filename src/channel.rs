use std::io::Write as _;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

/// Where a transcript is delivered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// A tmux pane: the pinned one, or the active pane of the most recently used client.
    /// The text is submitted with Enter.
    #[default]
    Tmux,
    /// Whichever window has keyboard focus when the transcript is ready. The text is typed
    /// and left unsubmitted.
    Window,
}

impl Channel {
    pub const ALL: [Self; 2] = [Self::Tmux, Self::Window];

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|channel| channel.as_str() == value.trim())
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tmux => "tmux",
            Self::Window => "window",
        }
    }
}

/// Types `text` into the focused window through a Wayland virtual keyboard.
pub fn type_into_focused_window(text: &str) -> Result<()> {
    let mut wtype = Command::new("wtype")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("run wtype (is it installed?)")?;
    wtype
        .stdin
        .take()
        .context("open wtype stdin")?
        .write_all(text.as_bytes())
        .context("send text to wtype")?;
    let output = wtype.wait_with_output().context("wait for wtype")?;
    if !output.status.success() {
        bail!("wtype: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_round_trip_through_their_names() {
        for channel in Channel::ALL {
            assert_eq!(Channel::parse(channel.as_str()), Some(channel));
        }
    }

    #[test]
    fn parse_rejects_unknown_channels() {
        assert_eq!(Channel::parse("carrier-pigeon"), None);
    }
}
