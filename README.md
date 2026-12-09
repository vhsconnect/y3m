# y3m

y3m is a push-to-talk dictation hub for Linux. You hold a key, speak, and the
words are transcribed on your own machine with Whisper; no audio leaves it.
The transcript is either typed into whichever window has focus or sent to a
tmux pane and submitted, which makes it a hands-free way to direct coding
agents and other interactive terminal sessions. While you speak, music and
other playback are turned down, and brought back when you release the key. It
runs in the background and reports each step as a desktop notification; an
optional window lists your tmux sessions and lets you watch one in an embedded
terminal. It needs PipeWire with WirePlumber and a wlroots compositor such as
sway.

## Commands

Build and start it from the Nix dev shell:

```sh
nix develop -c cargo run --release -- daemon
```

Everything else is a command to the running hub. Inside the dev shell the
binary is `./target/release/y3m`.

| Command | What it does |
|---|---|
| `y3m` | Start the hub and open its window, or show the window if a hub is already running |
| `y3m daemon` | Start the hub in the background, without a window |
| `y3m show` | Open the window of the running hub |
| `y3m quit` | Stop the running hub |
| `y3m ptt <down\|up\|toggle>` | Start or stop recording |
| `y3m channel <tmux\|window>` | Send transcripts to a tmux pane, or type them into the focused window |
| `y3m output <node name\|auto>` | The sink y3m plays through; `auto` lets WirePlumber pick. Stored in the config file |
| `y3m pin <pane-id>` | Send dictation to one tmux pane, for example `%12` |
| `y3m unpin` | Follow the most recently used tmux pane again |
| `y3m view <session>` | Show a tmux session in the window |
| `y3m duck <0-100>` | Playback loudness while speaking: 0 mutes, 100 leaves it alone |
| `y3m config` | Print the config file path and the settings it yields |
| `y3m fetch-model` | Download the speech model |

`channel`, `pin` and `duck` last until the hub stops. Starting values come from
`~/.config/y3m/config.toml`; `output` is written back to it when changed.

In the window, these keys work even while a watched terminal has focus, so
that terminal never receives them:

| Key | What it does |
|---|---|
| `Ctrl+H` / `Ctrl+L` | Watch the previous or next session |
| `Ctrl+K` / `Ctrl+J` | Step to the previous or next pane of the watched session, switching to its window |

To hold a key to talk in sway:

```
bindsym --no-repeat F5 exec /path/to/y3m ptt down
bindsym --release F5 exec /path/to/y3m ptt up
```

[how.md](how.md) explains how it works inside, including the config file and
the two changes that make transcription fast.
