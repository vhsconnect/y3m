use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use toml_edit::{DocumentMut, value};

use crate::channel::Channel;
use crate::stt;

/// Settings read once at startup. Changes made while the hub runs last until it stops, except
/// `output`, which the window writes back when it is changed.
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
    /// PipeWire node name of the sink that audio leaves `y3m` through; `None` lets WirePlumber
    /// pick, which is normally the best other output.
    pub output: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            channel: Channel::default(),
            duck_percent: 25,
            notifications: true,
            model: None,
            output: None,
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

    /// Stores `output` in the config file, creating it when needed and leaving every other
    /// setting and comment as it is. `None` removes the key, which means "let WirePlumber pick".
    pub fn set_output(output: Option<&str>) -> Result<PathBuf> {
        let path = Self::path();
        Self::write_output(&path, output)?;
        Ok(path)
    }

    fn write_output(path: &Path, output: Option<&str>) -> Result<()> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("read config {}", path.display()));
            }
        };
        let mut document: DocumentMut = text
            .parse()
            .with_context(|| format!("parse config {}", path.display()))?;
        match output {
            Some(name) => {
                let inserted = !document.contains_key("output");
                document["output"] = value(name);
                if inserted
                    && document.len() > 1
                    && let Some(mut key) = document.key_mut("output")
                {
                    // A new setting starts on its own paragraph, like the others.
                    key.leaf_decor_mut().set_prefix("\n");
                }
            }
            None => {
                document.remove("output");
            }
        }
        let mut text = document.to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        fs::write(path, text)?;
        Ok(())
    }

    fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        if config.duck_percent > 100 {
            bail!(
                "duck_percent must be between 0 and 100, got {}",
                config.duck_percent
            );
        }
        // The name goes into the loopback module's arguments, which are read as a quoted string.
        if let Some(output) = &config.output
            && output.contains(['"', '\\', '\n'])
        {
            bail!("output must be a PipeWire node name, got {output:?}");
        }
        Ok(config)
    }
}

impl fmt::Display for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "channel = \"{}\"", self.channel.as_str())?;
        writeln!(formatter, "duck_percent = {}", self.duck_percent)?;
        writeln!(formatter, "notifications = {}", self.notifications)?;
        writeln!(formatter, "model = \"{}\"", self.model_path().display())?;
        match &self.output {
            Some(name) => write!(formatter, "output = \"{name}\""),
            None => write!(formatter, "# output: not set, WirePlumber picks the sink"),
        }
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
            output = "alsa_output.usb-DAC-01.analog-stereo"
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
                output: Some("alsa_output.usb-DAC-01.analog-stereo".into()),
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

    #[test]
    fn writing_the_output_keeps_the_rest_of_the_file() {
        let directory = tempfile();
        let path = directory.join("y3m/config.toml");

        Config::write_output(&path, Some("alsa_output.usb-DAC-01.analog-stereo")).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert_eq!(
            written,
            "output = \"alsa_output.usb-DAC-01.analog-stereo\"\n"
        );

        fs::write(
            &path,
            "# where transcripts go\nchannel = \"window\"\n\n# ducking\nduck_percent = 50\n",
        )
        .unwrap();
        Config::write_output(&path, Some("jamesdsp_sink")).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("# where transcripts go\nchannel = \"window\"\n"),
            "{written}"
        );
        assert!(written.contains("duck_percent = 50\n"), "{written}");
        assert!(
            written.ends_with("duck_percent = 50\n\noutput = \"jamesdsp_sink\"\n"),
            "a new setting gets a paragraph of its own: {written}"
        );
        assert_eq!(
            Config::parse(&written).unwrap().output.as_deref(),
            Some("jamesdsp_sink")
        );

        Config::write_output(&path, None).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert!(!written.contains("output"), "{written}");
        assert!(written.contains("duck_percent = 50"), "{written}");
        let _ = fs::remove_dir_all(directory);
    }

    /// A unique empty directory under the temp dir; the test is the only writer.
    fn tempfile() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let index = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("y3m-config-test-{}-{index}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        directory
    }
}
