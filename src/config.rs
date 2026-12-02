use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::channel::Channel;
use crate::stt;

/// Settings read once at startup. Changes made while the hub runs last until it stops.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where transcripts are delivered.
    pub channel: Channel,
    /// Playback loudness while speaking, from 0 (mute) to 100 (no ducking).
    pub duck_percent: u8,
    /// Whether push-to-talk progress is shown as desktop notifications.
    pub notifications: bool,
    /// Whisper model file; a leading `~/` is the home directory.
    pub model: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            channel: Channel::default(),
            duck_percent: 25,
            notifications: true,
            model: None,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home().map(|home| home.join(".config")))
            .unwrap_or_else(std::env::temp_dir)
            .join("y3m")
            .join("config.toml")
    }

    /// Reads the config file. A missing file is not an error and yields the defaults.
    pub fn load() -> Result<Self> {
        let path = Self::path();
        match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("config {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("read config {}", path.display())),
        }
    }

    pub fn model_path(&self) -> PathBuf {
        match &self.model {
            Some(model) => expand_home(model),
            None => stt::default_model_path(),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        if config.duck_percent > 100 {
            bail!(
                "duck_percent must be between 0 and 100, got {}",
                config.duck_percent
            );
        }
        Ok(config)
    }
}

impl fmt::Display for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "channel = \"{}\"", self.channel.as_str())?;
        writeln!(formatter, "duck_percent = {}", self.duck_percent)?;
        writeln!(formatter, "notifications = {}", self.notifications)?;
        write!(formatter, "model = \"{}\"", self.model_path().display())
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn expand_home(path: &std::path::Path) -> PathBuf {
    match (path.strip_prefix("~"), home()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod fixtures {
        pub const COMPLETE: &str = r#"
            channel = "window"
            duck_percent = 50
            notifications = false
            model = "/models/ggml-base.en.bin"
        "#;
        pub const PARTIAL: &str = "duck_percent = 0\n";
        pub const UNKNOWN_KEY: &str = "duck_precent = 50\n";
        pub const UNKNOWN_CHANNEL: &str = "channel = \"carrier-pigeon\"\n";
        pub const OUT_OF_RANGE: &str = "duck_percent = 150\n";
    }

    #[test]
    fn reads_every_setting() {
        assert_eq!(
            Config::parse(fixtures::COMPLETE).unwrap(),
            Config {
                channel: Channel::Window,
                duck_percent: 50,
                notifications: false,
                model: Some("/models/ggml-base.en.bin".into()),
            }
        );
    }

    #[test]
    fn an_empty_file_gives_the_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn settings_left_out_keep_their_defaults() {
        assert_eq!(
            Config::parse(fixtures::PARTIAL).unwrap(),
            Config {
                duck_percent: 0,
                ..Config::default()
            }
        );
    }

    #[test]
    fn rejects_misspelled_settings() {
        let error = Config::parse(fixtures::UNKNOWN_KEY).unwrap_err();

        assert!(error.to_string().contains("duck_precent"), "{error}");
    }

    #[test]
    fn rejects_unknown_channels() {
        assert!(Config::parse(fixtures::UNKNOWN_CHANNEL).is_err());
    }

    #[test]
    fn rejects_a_duck_percent_above_one_hundred() {
        let error = Config::parse(fixtures::OUT_OF_RANGE).unwrap_err();

        assert!(error.to_string().contains("150"), "{error}");
    }

    #[test]
    fn expands_a_leading_home_shorthand() {
        let Some(home) = home() else {
            return;
        };

        assert_eq!(
            expand_home("~/models/m.bin".as_ref()),
            home.join("models/m.bin")
        );
        assert_eq!(
            expand_home("/abs/m.bin".as_ref()),
            PathBuf::from("/abs/m.bin")
        );
    }
}
