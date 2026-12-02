use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Notifications carrying this tag replace one another instead of piling up.
const STACK_TAG_HINT: &str = "string:x-canonical-private-synchronous:y3m";

struct Notification {
    summary: String,
    body: String,
    timeout: Duration,
}

/// Shows desktop notifications through `notify-send`, one at a time and in order.
pub struct Notifier {
    queue: Option<mpsc::Sender<Notification>>,
}

impl Notifier {
    pub fn spawn(enabled: bool) -> Self {
        if !enabled {
            return Self { queue: None };
        }
        let (queue, notifications) = mpsc::channel::<Notification>();
        // Without the thread, sends fail silently and the hub simply runs without notifications.
        let _ = thread::Builder::new()
            .name("y3m-notify".into())
            .spawn(move || {
                for notification in notifications {
                    let _ = Command::new("notify-send")
                        .args(["--app-name", "y3m", "--hint", STACK_TAG_HINT])
                        .arg("--expire-time")
                        .arg(notification.timeout.as_millis().to_string())
                        .arg("--")
                        .arg(notification.summary)
                        .arg(escape_markup(&notification.body))
                        .status();
                }
            });
        Self { queue: Some(queue) }
    }

    pub fn show(&self, summary: &str, body: &str, timeout: Duration) {
        if let Some(queue) = &self.queue {
            let _ = queue.send(Notification {
                summary: summary.to_owned(),
                body: body.to_owned(),
                timeout,
            });
        }
    }
}

/// Notification daemons render the body as markup, so a transcript containing `<` or `&`
/// would otherwise be mangled or dropped.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(
            escape_markup("Run the tests again."),
            "Run the tests again."
        );
    }

    #[test]
    fn markup_characters_are_escaped() {
        assert_eq!(
            escape_markup("if a < b && b > c"),
            "if a &lt; b &amp;&amp; b &gt; c"
        );
    }
}
