# How y3m works

y3m is a hub for directing interactive terminal sessions by voice. You hold a
key, speak, and the transcript is delivered over a *channel*: into a tmux pane
and submitted, or typed into whichever window has focus. While you speak,
everything else playing on the machine is turned down. The hub runs in the
background; its window, which shows the tmux sessions you are working with, is
optional.

It targets Linux with PipeWire, WirePlumber and a wlroots compositor such as
sway. tmux is only needed for the tmux channel and the session view.

## The path of one utterance

```
 sway keybinding                    hub (GPUI, main thread)
 ───────────────                    ───────────────────────
 y3m ptt down ──unix socket──▶ resolve destination, start recording
                                    │                │
                                    ▼                ▼
                             audio thread       duck playback
                             (mic capture)
 y3m ptt up ────unix socket──▶ wait 150 ms, stop capture, restore volume
                                    │
                                    ▼ mono 16 kHz samples
                               stt thread (whisper.cpp)
                                    │
                                    ▼ transcript
                               channel ──▶ tmux pane + Enter, or focused window
```

Each step also raises a desktop notification (Recording, Transcribing, then
the transcript or the problem), so the cycle is visible with no window open.

## Pieces

One crate, one process, five threads.

| Module | Thread | Responsibility |
|---|---|---|
| `main.rs` | main | CLI dispatch; starts the services and the GPUI app; routes commands |
| `dictation.rs` | main | The push-to-talk state machine (idle → recording → transcribing) and its settings |
| `hub.rs` | main | The optional window: sidebar, controls, session view |
| `terminal.rs` | main | Binds the embedded Ghostty terminal to this GPUI version |
| `audio.rs` | `y3m-audio` | PipeWire loop: virtual sink, output choice, ducking, microphone capture |
| `stt.rs` | `y3m-stt` | Loads the Whisper model once, transcribes recordings from a queue |
| `ipc.rs` | `y3m-ipc` | Unix socket that accepts commands from other processes |
| `notify.rs` | `y3m-notify` | Desktop notifications through `notify-send`, in order |
| `channel.rs` | (called from background tasks) | The channel setting; types into the focused window |
| `tmux.rs` | (called from background tasks) | Lists panes, finds the focused pane, sends text |
| `config.rs` | — | Reads the config file at startup |

The worker threads never touch application state. Each reports through a
queue, and `Dictation` turns those events into state changes on the main
thread. Commands to the audio thread go the other way through a PipeWire
channel attached to its loop.

### Running without a window

`Dictation` is a GPUI entity that exists for the whole life of the process.
The window is a second entity, `Hub`, that only observes it. `y3m daemon`
starts the process with no window, `y3m show` opens one, and closing it leaves
the hub running; only `y3m quit` or a signal stops it. Running `y3m` when a hub
is already up just shows its window.

The tmux pane list is polled by the window, so a hub with no window does not
talk to tmux unless the tmux channel needs a target.

### Ducking: the virtual sink

The app loads PipeWire's loopback module inside its own process. The capture
side is a sink named `y3m`; the playback side, `y3m.playback`, is an ordinary
output stream. The hub makes `y3m` the configured default sink, so every
application plays into it, and WirePlumber links the playback side to the
chosen sink, or the best hardware output when none is chosen.

Ducking is a volume change on `y3m.playback`. The level is a percentage of
perceived loudness (10 dB per halving), not the cubic scale mixers display,
where 25% is already about −36 dB and sounds like silence.

### Choosing where y3m plays

WirePlumber links `y3m.playback` to the sink chosen under *playback goes to*
in the sidebar. The choice is a PipeWire `node.name`, written back to the
config file as `output` so it survives a restart, and applied at once: the hub
sets the stream's `target.object` metadata, which is also how mixers move a
stream. `y3m output <name>` and `y3m output auto` do the same without a window.
With no choice, WirePlumber links the stream to the best other output. It never
links it back into the `y3m` sink, because both ends carry the same
`node.link-group`.

The footer shows where the stream is actually going. That can differ from the
choice for a moment, and it is the thing to check when a DSP such as JamesDSP
is in the chain: such tools route every new stream through themselves, which
with `y3m` as the default output makes a loop (app → DSP → `y3m` → DSP) and
silences the hardware. Picking the hardware sink explicitly breaks the loop:
app → DSP → `y3m` → hardware. The hub re-asserts the choice a few times if
another tool links the stream elsewhere as it appears.

Because both streams belong to the hub process, they disappear when it exits
and audio falls back to the hardware sink. The previous default is handed back
on quit, SIGINT and SIGTERM. It is also written to
`previous-default-sink` in the state directory, so a hub that was killed can
restore it on the next start.

If something else changes the default sink while the hub runs, audio bypasses
`y3m` and ducking stops until restart. The sidebar says so.

### Microphone

A capture stream asks PipeWire for mono 32-bit float at 16 kHz, which is what
Whisper wants, so PipeWire does the resampling and downmixing. The stream
stays connected but inactive and is activated only while the key is held, so
the microphone is not live the rest of the time. The cost is roughly 125 ms of
wake-up latency on the first press after idle.

### Channels

A channel is a place a transcript can be delivered. The config file sets the
channel the hub starts on; the sidebar and `y3m channel` change it for the
running hub.

| Channel | Destination | Submitted | Fixed at |
|---|---|---|---|
| `tmux` | the pinned pane, else the active pane of the most recently used tmux client | yes, with Enter | key down |
| `window` | whichever window has keyboard focus | no | delivery |

The `window` channel types through a Wayland virtual keyboard by running
`wtype`. It works with any application and any terminal, including one that is
ssh'd into another machine, because the text arrives as ordinary keystrokes.
The cost is that it cannot aim at a background window: if focus moves between
releasing the key and the transcript arriving, the text follows the focus. A
trailing space is added so consecutive utterances do not run together.

For the `tmux` channel the pane is resolved when the key goes down, so
changing focus while you speak does not redirect the text.

### tmux target and session view

`tmux list-clients` gives the active pane of the most recently used client;
that is the default target. A pane can be pinned instead, from the sidebar or
with `y3m pin`.

The session view is a real tmux client running inside an embedded Ghostty
terminal. It attaches to a *grouped* session named `y3m-view-<session>`, which
shares the original session's windows but has its own current window. Clicking
a pane in the sidebar therefore switches the hub's view without moving the
window in your own terminal. The client attaches with `ignore-size`, which
does two things: it stops the view from resizing your windows, and it marks
the client so the hub can exclude its own views when it looks for the pane you
last used. The grouped session is destroyed when the view closes.

Text is sent with `send-keys -l`, followed 80 ms later by Enter. The gap
exists because TUIs such as Claude Code treat text and Enter arriving together
as a paste.

### Commands

Other processes drive the hub by writing one line to
`$XDG_RUNTIME_DIR/y3m.sock`; the `y3m` binary does this when given arguments.

```
y3m                        start the hub and open its window
y3m daemon                 start the hub with no window
y3m show | quit            open the window of, or stop, the running hub
y3m ptt <down|up|toggle>   y3m channel <tmux|window>
y3m pin <pane-id>          y3m output <node name|auto>
y3m view <session>         y3m duck <0-100>
```

`y3m fetch-model` and `y3m config` do not use the socket. The socket doubles as
the single-instance check.

### Configuration

Settings are read once at startup from `$XDG_CONFIG_HOME/y3m/config.toml`,
normally `~/.config/y3m/config.toml`. Every key is optional; the values below
are the defaults.

```toml
# Where transcripts go: "tmux" or "window".
channel = "tmux"

# Playback loudness while speaking: 0 mutes, 100 leaves playback alone.
duck_percent = 25

# Show push-to-talk progress as desktop notifications.
notifications = true

# Whisper model file. Defaults to ggml-small.en.bin in the data directory.
# model = "~/models/ggml-base.en.bin"

# PipeWire node name of the sink y3m plays through. Unset, WirePlumber picks the
# best other output. The sidebar's "playback goes to" list writes this key.
# output = "alsa_output.usb-Feixiang_USB_HIFI_Audio-01.analog-stereo"
```

The file gives the starting values. Changing the channel or the ducking level
from the sidebar or the command line lasts until the hub stops; it is not
written back. The output sink is the exception: the sidebar and `y3m output`
store it in the file. A misspelled key or an out-of-range value is an error:
the hub still starts, on the defaults, and reports the problem in the window
and as a notification. `y3m config` prints the path and the settings the file
yields.

## Optimizations

Transcription latency went from 45 s to about 1 s per utterance. Both steps
are easy to undo by accident.

### 1. SIMD flags for whisper.cpp (45 s → 6 s)

whisper.cpp detects CPU features through `-march=native`. Nix's compiler
wrapper strips that flag, and whisper.cpp also turns its explicit feature
flags off by default when `SOURCE_DATE_EPOCH` is set, as it is in a Nix shell.
The result compiles and runs correctly, but without AVX2, and an 11 s clip
took 45 s.

`flake.nix` sets `GGML_NATIVE=OFF` and turns on `GGML_SSE42`, `GGML_AVX`,
`GGML_AVX2`, `GGML_BMI2`, `GGML_FMA` and `GGML_F16C`. The build script of
`whisper-rs-sys` forwards `GGML_*` variables to CMake.

Consequences:

- Build inside `nix develop`. A build outside it gets the slow library with no
  warning.
- The build script does not notice when these variables change. After editing
  them, run `cargo clean -p whisper-rs-sys`.
- The binary requires a CPU with AVX2.

### 2. Encoder window sized to the recording (6 s → about 1 s)

Whisper always encodes a 30 s window (1500 frames), however short the audio
is, so a 4 s utterance cost the same 6 s as an 11 s one. `stt.rs` sets the
window to the length of the recording plus a margin
(`AUDIO_CTX_PER_SECOND`, `AUDIO_CTX_MARGIN`).

Making the window too small breaks decoding: below roughly 300 frames Whisper
repeats the phrase several times or stalls for 5–14 s. Two safeguards:

- `MIN_AUDIO_CTX` keeps the window at 384 frames or more. Across 16 test clips
  from 0.6 s to 11 s, nothing repeated at 320 frames or above.
- If a transcript still contains a phrase immediately followed by itself, it
  is transcribed again with the full window before being sent.

Measured on a Core Ultra 7 155U with `small.en`, while another hub was also
running:

| Recording | Window (frames) | Time |
|---|---|---|
| 1–4 s | 384 | 1.1–1.3 s |
| 8 s | 528 | 1.9 s |
| 11 s | 678 | 2.9 s |

The smaller window costs a little accuracy on unusual words compared with the
full window.

### 3. Smaller things

- **Threads.** Whisper runs on at most 8 threads. On a 2 P-core + 8 E-core
  CPU, 8 and 10 threads were fastest; 12 was slower.
- **Model loaded once.** The model and its inference state stay in memory on
  the `y3m-stt` thread; loading takes about 250 ms and happens at startup.
- **Silence gate.** A recording whose RMS is below `SILENCE_RMS` is not sent
  to Whisper at all. A muted microphone delivers digital silence, which
  Whisper transcribes as "you".
- **Short recordings dropped.** Anything under 0.25 s is discarded before
  transcription, which also makes accidental key taps harmless.
- **Release tail.** Capture continues for 150 ms after the key is released so
  the end of the last word is not cut off.
