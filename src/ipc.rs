use std::env;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;

use anyhow::{Context as _, Result, bail};

use crate::channel::Channel;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    PttDown,
    PttUp,
    PttToggle,
    /// Send dictation to this tmux pane id until unpinned.
    Pin(String),
    Unpin,
    /// Show this tmux session in the hub.
    View(String),
    /// Playback volume while speaking, in percent.
    Duck(u8),
    /// Where transcripts are delivered.
    Channel(Channel),
    /// Node name of the sink `y3m` plays through; `None` leaves the choice to WirePlumber.
    Output(Option<String>),
    /// Open the hub window, or bring it forward.
    Show,
    /// Stop the hub.
    Quit,
}

impl Command {
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        let command = match (words.next()?, words.next()) {
            ("ptt", Some("down")) => Self::PttDown,
            ("ptt", Some("up")) => Self::PttUp,
            ("ptt", Some("toggle")) => Self::PttToggle,
            ("pin", Some(pane)) => Self::Pin(pane.to_owned()),
            ("unpin", None) => Self::Unpin,
            ("view", Some(session)) => Self::View(session.to_owned()),
            ("duck", Some(percent)) => Self::Duck(parse_percent(percent)?),
            ("channel", Some(channel)) => Self::Channel(Channel::parse(channel)?),
            ("output", Some("auto")) => Self::Output(None),
            ("output", Some(name)) => Self::Output(Some(name.to_owned())),
            ("show", None) => Self::Show,
            ("quit", None) => Self::Quit,
            _ => return None,
        };
        words.next().is_none().then_some(command)
    }

    fn to_line(&self) -> String {
        match self {
            Self::PttDown => "ptt down".into(),
            Self::PttUp => "ptt up".into(),
            Self::PttToggle => "ptt toggle".into(),
            Self::Pin(pane) => format!("pin {pane}"),
            Self::Unpin => "unpin".into(),
            Self::View(session) => format!("view {session}"),
            Self::Duck(percent) => format!("duck {percent}"),
            Self::Channel(channel) => format!("channel {}", channel.as_str()),
            Self::Output(None) => "output auto".into(),
            Self::Output(Some(name)) => format!("output {name}"),
            Self::Show => "show".into(),
            Self::Quit => "quit".into(),
        }
    }
}

fn parse_percent(value: &str) -> Option<u8> {
    value.parse().ok().filter(|percent| *percent <= 100)
}

pub fn socket_path() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("y3m.sock")
}

pub fn send(command: Command) -> Result<()> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("connect to {} (is the hub running?)", path.display()))?;
    writeln!(stream, "{}", command.to_line()).context("send command to the hub")
}

pub fn listen(commands: async_channel::Sender<Command>) -> Result<()> {
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        bail!("another y3m hub is already listening on {}", path.display());
    }
    // A socket nobody answers on is left over from a hub that did not exit cleanly.
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;

    thread::Builder::new()
        .name("y3m-ipc".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let Some(command) = Command::parse(&line) else {
                        continue;
                    };
                    if commands.send_blocking(command).is_err() {
                        return;
                    }
                }
            }
        })
        .context("spawn ipc thread")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_round_trip_through_their_wire_form() {
        for command in [
            Command::PttDown,
            Command::PttUp,
            Command::PttToggle,
            Command::Pin("%12".into()),
            Command::Unpin,
            Command::View("main".into()),
            Command::Duck(40),
            Command::Channel(Channel::Window),
            Command::Output(None),
            Command::Output(Some("alsa_output.usb".into())),
            Command::Show,
            Command::Quit,
        ] {
            assert_eq!(Command::parse(&command.to_line()), Some(command));
        }
    }

    #[test]
    fn parse_tolerates_surrounding_whitespace() {
        assert_eq!(Command::parse(" ptt  down\n"), Some(Command::PttDown));
    }

    #[test]
    fn parse_rejects_unknown_or_malformed_commands() {
        for line in [
            "",
            "sideways",
            "ptt",
            "ptt sideways",
            "pin",
            "pin %1 %2",
            "unpin %1",
            "view",
            "duck",
            "duck 101",
            "duck loud",
            "duck -1",
            "duck 2.5",
            "channel",
            "channel smoke",
            "output",
            "output auto now",
            "show now",
            "quit now",
        ] {
            assert_eq!(Command::parse(line), None, "{line:?}");
        }
    }
}
