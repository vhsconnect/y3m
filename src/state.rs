use std::fs;
use std::io;
use std::path::PathBuf;

use crate::channel::Channel;

const DUCK_PERCENT_FILE: &str = "duck-percent";
const CHANNEL_FILE: &str = "channel";

pub fn directory() -> PathBuf {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    state_home.join("y3m")
}

pub fn load_duck_percent() -> Option<u8> {
    parse_percent(&fs::read_to_string(directory().join(DUCK_PERCENT_FILE)).ok()?)
}

pub fn save_duck_percent(percent: u8) -> io::Result<()> {
    fs::create_dir_all(directory())?;
    fs::write(directory().join(DUCK_PERCENT_FILE), percent.to_string())
}

pub fn load_channel() -> Option<Channel> {
    Channel::parse(&fs::read_to_string(directory().join(CHANNEL_FILE)).ok()?)
}

pub fn save_channel(channel: Channel) -> io::Result<()> {
    fs::create_dir_all(directory())?;
    fs::write(directory().join(CHANNEL_FILE), channel.as_str())
}

pub fn parse_percent(value: &str) -> Option<u8> {
    value.trim().parse().ok().filter(|percent| *percent <= 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_percentages_up_to_one_hundred() {
        assert_eq!(parse_percent("0"), Some(0));
        assert_eq!(parse_percent(" 25\n"), Some(25));
        assert_eq!(parse_percent("100"), Some(100));
    }

    #[test]
    fn rejects_values_that_are_not_percentages() {
        for value in ["", "101", "-1", "half", "2.5"] {
            assert_eq!(parse_percent(value), None, "{value:?}");
        }
    }
}
