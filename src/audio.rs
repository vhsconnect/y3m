use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::fs;
use std::io::Cursor;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::PathBuf;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::{self, JoinHandle};

use anyhow::{Context as _, Result, anyhow, bail};
use pipewire as pw;
use pw::metadata::Metadata;
use pw::node::Node;
use pw::properties::properties;
use pw::registry::GlobalObject;
use pw::spa;
use pw::types::ObjectType;
use spa::pod::serialize::PodSerializer;
use spa::pod::{Object, Pod, Property, Value, ValueArray};
use spa::support::system::IoFlags;
use spa::utils::dict::DictRef;

use crate::stt::SAMPLE_RATE;

const SINK_NAME: &str = "y3m";
const PLAYBACK_NAME: &str = "y3m.playback";
const CONFIGURED_SINK_KEY: &str = "default.configured.audio.sink";
const OWN_SINK_VALUE: &str = r#"{"name":"y3m"}"#;
const JSON_TYPE: &str = "Spa:String:JSON";
/// WirePlumber reads this metadata entry, for a stream's node id, as the node name to link to.
const TARGET_KEY: &str = "target.object";
const LEGACY_TARGET_KEY: &str = "target.node";
const STRING_TYPE: &str = "Spa:String";
/// How often the output is re-asserted after the stream is linked elsewhere; another tool may
/// also be setting the target when the stream appears.
const MAX_TARGET_ASSERTS: u8 = 4;

/// Perceived loudness halves for every 10 dB of attenuation.
const LOUDNESS_EXPONENT: f32 = 1.661;
const MAX_RECORDING_SAMPLES: usize = SAMPLE_RATE as usize * 60 * 5;
const SIGNAL_EXIT_CODE: i32 = 130;

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

#[derive(Debug)]
pub enum AudioCommand {
    /// Playback loudness while ducked, as a fraction of full; `None` restores full volume.
    Duck(Option<f32>),
    StartCapture,
    StopCapture,
    /// Node name of the sink `y3m.playback` should be linked to; `None` clears the choice.
    SetOutput(Option<String>),
    Shutdown,
}

#[derive(Debug)]
pub enum AudioEvent {
    /// The virtual sink exists and is the default output.
    SinkReady,
    /// Something else changed the default output, so playback no longer passes through the sink.
    Bypassed,
    /// The sinks other than `y3m` that exist now.
    Outputs(Vec<Output>),
    /// The node name of the sink `y3m.playback` is linked to, or `None` when it is unlinked.
    OutputLinked(Option<String>),
    /// Mono f32 samples at [`SAMPLE_RATE`].
    Captured(Vec<f32>),
    Failed(String),
}

/// A sink the user can send `y3m`'s output through.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Output {
    /// The PipeWire `node.name`, which is what the config file stores.
    pub name: String,
    /// The name mixers show.
    pub description: String,
}

pub struct AudioHandle {
    commands: pw::channel::Sender<AudioCommand>,
    thread: Option<JoinHandle<()>>,
}

impl AudioHandle {
    pub fn send(&self, command: AudioCommand) {
        let _ = self.commands.send(command);
    }

    /// Hands the default output back and waits for the audio thread to finish.
    pub fn shutdown(&mut self) {
        self.send(AudioCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn spawn(
    events: async_channel::Sender<AudioEvent>,
    output: Option<String>,
) -> Result<AudioHandle> {
    let (commands, receiver) = pw::channel::channel();
    let thread = thread::Builder::new()
        .name("y3m-audio".into())
        .spawn(move || {
            if let Err(error) = run(receiver, events.clone(), output) {
                let _ = events.send_blocking(AudioEvent::Failed(format!("{error:#}")));
            }
        })
        .context("spawn audio thread")?;
    Ok(AudioHandle {
        commands,
        thread: Some(thread),
    })
}

/// The nodes and links the registry has shown, enough to list the sinks and to tell where
/// `y3m.playback` is actually going.
#[derive(Default)]
struct Catalog {
    /// `node.name` by global id.
    names: HashMap<u32, String>,
    /// Link global id → (output node id, input node id).
    links: HashMap<u32, (u32, u32)>,
    /// Sinks other than our own: `node.name` → `node.description`.
    sinks: BTreeMap<String, String>,
}

impl Catalog {
    /// Records a new global; true when the sinks or the links changed.
    fn add(&mut self, global: &GlobalObject<&DictRef>) -> bool {
        let Some(props) = &global.props else {
            return false;
        };
        match global.type_ {
            ObjectType::Node => {
                let Some(name) = props.get("node.name") else {
                    return false;
                };
                self.names.insert(global.id, name.to_owned());
                if props.get("media.class") == Some("Audio/Sink") && name != SINK_NAME {
                    let description = props.get("node.description").unwrap_or(name);
                    return self
                        .sinks
                        .insert(name.to_owned(), description.to_owned())
                        .is_none_or(|old| old != description);
                }
            }
            ObjectType::Link => {
                let ends = props
                    .get("link.output.node")
                    .zip(props.get("link.input.node"))
                    .and_then(|(out, input)| Some((out.parse().ok()?, input.parse().ok()?)));
                if let Some(ends) = ends {
                    return self.links.insert(global.id, ends).is_none();
                }
            }
            _ => {}
        }
        false
    }

    /// Forgets a removed global; true when the sinks or the links changed.
    fn remove(&mut self, id: u32) -> bool {
        let changed = self.links.remove(&id).is_some();
        if let Some(name) = self.names.remove(&id)
            && self.sinks.contains_key(&name)
            && !self.names.values().any(|other| other == &name)
        {
            self.sinks.remove(&name);
            return true;
        }
        changed
    }

    fn outputs(&self) -> Vec<Output> {
        self.sinks
            .iter()
            .map(|(name, description)| Output {
                name: name.clone(),
                description: description.clone(),
            })
            .collect()
    }

    /// The `node.name` of the first sink that `node` is linked to, if any.
    fn linked_to(&self, node: Option<u32>) -> Option<String> {
        let node = node?;
        self.links
            .values()
            .find(|(output, _)| *output == node)
            .and_then(|(_, input)| self.names.get(input).cloned())
    }
}

#[derive(Default)]
struct Routing {
    metadata: Option<Metadata>,
    playback: Option<Node>,
    /// Current raw value of the configured default sink.
    configured: Option<String>,
    /// Value to hand back on shutdown.
    previous: Option<String>,
    metadata_synced: bool,
    sink_present: bool,
    claimed: bool,
    ducked_to: Option<f32>,
    /// Global id of `y3m.playback`, the subject of its `target.object` entry.
    playback_id: Option<u32>,
    /// The sink the user chose for `y3m.playback`; `None` leaves the choice to WirePlumber.
    output: Option<String>,
    /// Where `y3m.playback` was linked at the last report.
    linked_to: Option<String>,
    target_asserts: u8,
    reported_outputs: Vec<Output>,
    catalog: Catalog,
}

impl Routing {
    fn try_claim(&mut self, events: &async_channel::Sender<AudioEvent>) {
        if self.claimed || !self.sink_present || !self.metadata_synced {
            return;
        }
        let Some(metadata) = &self.metadata else {
            return;
        };
        self.previous = if self.configured.as_deref().is_some_and(is_own_sink) {
            // A hub that died without handing the default back left its own name behind.
            read_previous_default()
        } else {
            let _ = write_previous_default(self.configured.as_deref());
            self.configured.clone()
        };
        metadata.set_property(
            0,
            CONFIGURED_SINK_KEY,
            Some(JSON_TYPE),
            Some(OWN_SINK_VALUE),
        );
        self.claimed = true;
        self.apply_output();
        let _ = events.send_blocking(AudioEvent::SinkReady);
    }

    fn on_configured_changed(
        &mut self,
        value: Option<&str>,
        events: &async_channel::Sender<AudioEvent>,
    ) {
        self.configured = value.map(str::to_owned);
        if self.claimed && !value.is_some_and(is_own_sink) {
            self.previous = self.configured.clone();
            self.claimed = false;
            let _ = fs::remove_file(previous_default_path());
            let _ = events.send_blocking(AudioEvent::Bypassed);
        }
    }

    fn release(&mut self) {
        if !self.claimed {
            return;
        }
        if let Some(metadata) = &self.metadata {
            metadata.set_property(
                0,
                CONFIGURED_SINK_KEY,
                self.previous.as_ref().map(|_| JSON_TYPE),
                self.previous.as_deref(),
            );
        }
        let _ = fs::remove_file(previous_default_path());
        self.claimed = false;
    }

    fn set_ducked(&mut self, ducked_to: Option<f32>) {
        self.ducked_to = ducked_to;
        self.apply_volume();
    }

    fn apply_volume(&self) {
        let Some(playback) = &self.playback else {
            return;
        };
        let bytes = volume_pod(self.ducked_to.map_or(1.0, linear_gain));
        if let Some(pod) = Pod::from_bytes(&bytes) {
            playback.set_param(spa::param::ParamType::Props, 0, pod);
        }
    }

    fn set_output(&mut self, output: Option<String>) {
        self.output = output;
        self.target_asserts = 0;
        self.apply_output();
    }

    /// Writes the chosen sink as `y3m.playback`'s target, or clears the entries so that
    /// WirePlumber picks. WirePlumber moves an existing stream when these change. `target.node`
    /// is the older key; it is consulted only when `target.object` is empty, and it is cleared
    /// either way so that no other tool's choice lingers.
    fn apply_output(&self) {
        let (Some(metadata), Some(id)) = (&self.metadata, self.playback_id) else {
            return;
        };
        match &self.output {
            Some(name) => {
                metadata.set_property(id, TARGET_KEY, Some(STRING_TYPE), Some(name));
                metadata.set_property(id, LEGACY_TARGET_KEY, None, None);
            }
            None => {
                metadata.set_property(id, TARGET_KEY, None, None);
                metadata.set_property(id, LEGACY_TARGET_KEY, None, None);
            }
        }
    }

    /// Reports the sinks and where `y3m.playback` is going, and has the chosen sink re-asserted
    /// when something else, such as a DSP that routes new streams through itself, linked it
    /// elsewhere meanwhile.
    fn report_outputs(&mut self, events: &async_channel::Sender<AudioEvent>) {
        let linked_to = self.catalog.linked_to(self.playback_id);
        if linked_to != self.linked_to {
            self.linked_to = linked_to.clone();
            let _ = events.send_blocking(AudioEvent::OutputLinked(linked_to));
        }
        let outputs = self.catalog.outputs();
        if outputs != self.reported_outputs {
            self.reported_outputs = outputs.clone();
            let _ = events.send_blocking(AudioEvent::Outputs(outputs));
        }
        if let Some(name) = &self.output
            && self
                .linked_to
                .as_deref()
                .is_some_and(|linked| linked != name)
            && self.target_asserts < MAX_TARGET_ASSERTS
        {
            self.target_asserts += 1;
            self.apply_output();
        }
    }
}

fn run(
    commands: pw::channel::Receiver<AudioCommand>,
    events: async_channel::Sender<AudioEvent>,
    output: Option<String>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("create pipewire loop")?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).context("create pipewire context")?;
    let core = context.connect_rc(None).context("connect to pipewire")?;
    let registry = core.get_registry_rc().context("get pipewire registry")?;

    let routing = Rc::new(RefCell::new(Routing {
        output: output.clone(),
        ..Routing::default()
    }));
    let metadata_listener = Rc::new(RefCell::new(None));
    let metadata_sync = Rc::new(Cell::new(None));
    let shutdown_sync = Rc::new(Cell::new(None));
    let exit_code = Rc::new(Cell::new(None::<i32>));

    let _core_listener = core
        .add_listener_local()
        .done({
            let routing = routing.clone();
            let events = events.clone();
            let metadata_sync = metadata_sync.clone();
            let shutdown_sync = shutdown_sync.clone();
            let mainloop = mainloop.clone();
            move |_, seq| {
                if shutdown_sync.get() == Some(seq) {
                    mainloop.quit();
                } else if metadata_sync.get() == Some(seq) {
                    let mut routing = routing.borrow_mut();
                    routing.metadata_synced = true;
                    routing.try_claim(&events);
                }
            }
        })
        .register();

    let _registry_listener = registry
        .add_listener_local()
        .global({
            let routing = routing.clone();
            let events = events.clone();
            let registry = registry.clone();
            let core = core.clone();
            let metadata_listener = metadata_listener.clone();
            let metadata_sync = metadata_sync.clone();
            move |global| {
                let catalog_changed = routing.borrow_mut().catalog.add(global);
                let Some(props) = global.props else {
                    return;
                };
                match global.type_ {
                    ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
                        let Ok(metadata) = registry.bind::<Metadata, _>(global) else {
                            return;
                        };
                        let listener = metadata
                            .add_listener_local()
                            .property({
                                let routing = routing.clone();
                                let events = events.clone();
                                move |subject, key, _, value| {
                                    if subject == 0 && key == Some(CONFIGURED_SINK_KEY) {
                                        routing.borrow_mut().on_configured_changed(value, &events);
                                    }
                                    0
                                }
                            })
                            .register();
                        metadata_listener.replace(Some(listener));
                        routing.borrow_mut().metadata = Some(metadata);
                        metadata_sync.set(core.sync(0).ok());
                    }
                    ObjectType::Node => match props.get("node.name") {
                        Some(SINK_NAME) => {
                            let mut routing = routing.borrow_mut();
                            routing.sink_present = true;
                            routing.try_claim(&events);
                        }
                        Some(PLAYBACK_NAME) => {
                            let Ok(node) = registry.bind::<Node, _>(global) else {
                                return;
                            };
                            let mut routing = routing.borrow_mut();
                            routing.playback = Some(node);
                            routing.playback_id = Some(global.id);
                            routing.apply_volume();
                            routing.apply_output();
                            routing.report_outputs(&events);
                        }
                        _ => {}
                    },
                    _ => {}
                }
                if catalog_changed {
                    routing.borrow_mut().report_outputs(&events);
                }
            }
        })
        .global_remove({
            let routing = routing.clone();
            let events = events.clone();
            move |id| {
                let mut routing = routing.borrow_mut();
                if routing.catalog.remove(id) {
                    routing.report_outputs(&events);
                }
            }
        })
        .register();

    load_virtual_sink(&context, output.as_deref())?;

    let recording = Rc::new(Cell::new(false));
    let samples = Rc::new(RefCell::new(Vec::<f32>::new()));
    let microphone = pw::stream::StreamRc::new(
        core.clone(),
        "y3m-microphone",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Communication",
            *pw::keys::NODE_NAME => "y3m.microphone",
        },
    )
    .context("create microphone stream")?;
    let _microphone_listener = microphone
        .add_local_listener_with_user_data((recording.clone(), samples.clone()))
        .process(|stream, (recording, samples)| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !recording.get() {
                return;
            }
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            let Some(bytes) = data
                .data()
                .and_then(|bytes| bytes.get(offset..offset + size))
            else {
                return;
            };
            let mut samples = samples.borrow_mut();
            let room = MAX_RECORDING_SAMPLES.saturating_sub(samples.len());
            samples.extend(
                bytes
                    .as_chunks::<{ size_of::<f32>() }>()
                    .0
                    .iter()
                    .take(room)
                    .map(|sample| f32::from_le_bytes(*sample)),
            );
        })
        .register()
        .context("listen to microphone stream")?;
    let format = microphone_format()?;
    let mut params = [Pod::from_bytes(&format).ok_or_else(|| anyhow!("invalid format pod"))?];
    microphone
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::INACTIVE,
            &mut params,
        )
        .context("connect microphone stream")?;

    let begin_shutdown = {
        let routing = routing.clone();
        let core = core.clone();
        let shutdown_sync = shutdown_sync.clone();
        let mainloop = mainloop.clone();
        move || {
            routing.borrow_mut().release();
            match core.sync(0) {
                Ok(seq) => shutdown_sync.set(Some(seq)),
                Err(_) => mainloop.quit(),
            }
        }
    };

    let _commands = commands.attach(mainloop.loop_(), {
        let routing = routing.clone();
        let events = events.clone();
        let microphone = microphone.clone();
        let begin_shutdown = begin_shutdown.clone();
        move |command| match command {
            AudioCommand::Duck(ducked_to) => routing.borrow_mut().set_ducked(ducked_to),
            AudioCommand::SetOutput(output) => routing.borrow_mut().set_output(output),
            AudioCommand::StartCapture => {
                samples.borrow_mut().clear();
                recording.set(true);
                let _ = microphone.set_active(true);
            }
            AudioCommand::StopCapture => {
                recording.set(false);
                let _ = microphone.set_active(false);
                let captured = std::mem::take(&mut *samples.borrow_mut());
                let _ = events.send_blocking(AudioEvent::Captured(captured));
            }
            AudioCommand::Shutdown => begin_shutdown(),
        }
    });

    let _signals = mainloop.loop_().add_io(signal_fd()?, IoFlags::IN, {
        let exit_code = exit_code.clone();
        move |fd| {
            let mut pending = 0u64;
            // SAFETY: reads the eventfd counter into a buffer of exactly its size.
            unsafe { libc::read(fd.as_raw_fd(), (&raw mut pending).cast(), size_of::<u64>()) };
            if exit_code.replace(Some(SIGNAL_EXIT_CODE)).is_none() {
                begin_shutdown();
            }
        }
    });

    mainloop.run();

    if let Some(code) = exit_code.get() {
        std::process::exit(code);
    }
    Ok(())
}

/// Loads a loopback whose capture side is a sink and whose playback side WirePlumber links to
/// `target`, or to the best other output. Both streams live in this process, so they vanish with
/// it. They share a link group, which is what stops WirePlumber from linking the playback side
/// back into the sink.
fn load_virtual_sink(context: &pw::context::Context, target: Option<&str>) -> Result<()> {
    let name = CString::new("libpipewire-module-loopback")?;
    let target = match target {
        Some(name) => format!("target.object = \"{name}\"\n"),
        None => String::new(),
    };
    let args = CString::new(format!(
        r#"{{
            audio.position = [ FL FR ]
            capture.props = {{
                node.name = "{SINK_NAME}"
                node.description = "y3m"
                node.link-group = "{SINK_NAME}"
                media.class = "Audio/Sink"
            }}
            playback.props = {{
                node.name = "{PLAYBACK_NAME}"
                node.description = "y3m output"
                node.link-group = "{SINK_NAME}"
                node.passive = true
                state.restore-props = false
                {target}}}
        }}"#
    ))?;
    // SAFETY: both strings are valid for the call and the context outlives the module, which
    // pipewire destroys together with the context.
    let module = unsafe {
        pw::sys::pw_context_load_module(
            context.as_raw_ptr(),
            name.as_ptr(),
            args.as_ptr(),
            ptr::null_mut(),
        )
    };
    if module.is_null() {
        bail!("load pipewire loopback module");
    }
    Ok(())
}

fn microphone_format() -> Result<Vec<u8>> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(1);
    let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    serialize(Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    }))
}

fn volume_pod(volume: f32) -> Vec<u8> {
    serialize(Value::Object(Object {
        type_: spa::utils::SpaTypes::ObjectParamProps.as_raw(),
        id: spa::param::ParamType::Props.as_raw(),
        properties: vec![Property::new(
            spa::sys::SPA_PROP_channelVolumes,
            Value::ValueArray(ValueArray::Float(vec![volume, volume])),
        )],
    }))
    .unwrap_or_default()
}

fn serialize(value: Value) -> Result<Vec<u8>> {
    Ok(PodSerializer::serialize(Cursor::new(Vec::new()), &value)
        .map_err(|error| anyhow!("serialize pod: {error:?}"))?
        .0
        .into_inner())
}

fn is_own_sink(value: &str) -> bool {
    value.split_whitespace().collect::<String>() == OWN_SINK_VALUE
}

/// Converts a fraction of perceived loudness to linear gain; 0.5 sounds half as loud (-10 dB).
/// The cubic scale mixers display is much steeper: its 25% is already close to inaudible.
fn linear_gain(loudness: f32) -> f32 {
    loudness.clamp(0.0, 1.0).powf(LOUDNESS_EXPONENT)
}

fn previous_default_path() -> PathBuf {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    state_home.join("y3m").join("previous-default-sink")
}

fn write_previous_default(value: Option<&str>) -> Result<()> {
    let path = previous_default_path();
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    fs::write(path, value.unwrap_or_default())?;
    Ok(())
}

fn read_previous_default() -> Option<String> {
    let value = fs::read_to_string(previous_default_path()).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Routes SIGINT and SIGTERM into the loop so the default output is handed back before exit.
fn signal_fd() -> Result<OwnedFd> {
    extern "C" fn on_signal(_: libc::c_int) {
        let fd = SIGNAL_FD.load(Ordering::Relaxed);
        let one = 1u64;
        // SAFETY: write(2) is async-signal-safe and `one` outlives the call.
        unsafe { libc::write(fd, (&raw const one).cast(), size_of::<u64>()) };
    }

    // SAFETY: plain syscall; the result is checked before use.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        bail!("create signal eventfd");
    }
    // SAFETY: `fd` is a fresh descriptor owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    SIGNAL_FD.store(fd.as_raw_fd(), Ordering::Relaxed);
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only performs an async-signal-safe write.
        unsafe {
            libc::signal(
                signal,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            )
        };
    }
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_its_own_sink_regardless_of_spacing() {
        assert!(is_own_sink(r#"{"name":"y3m"}"#));
        assert!(is_own_sink(r#"{ "name": "y3m" }"#));
    }

    #[test]
    fn other_sinks_are_not_its_own() {
        assert!(!is_own_sink(
            r#"{"name":"alsa_output.pci-0000_00_1f.3.hdmi-stereo"}"#
        ));
        assert!(!is_own_sink(r#"{"name":"y3m.playback"}"#));
    }

    #[test]
    fn volume_pod_is_a_valid_pod() {
        assert!(Pod::from_bytes(&volume_pod(0.5)).is_some());
    }

    #[test]
    fn halving_loudness_lowers_gain_by_ten_decibels() {
        let decibels = |gain: f32| 20.0 * gain.log10();

        assert_eq!(linear_gain(0.0), 0.0);
        assert!((decibels(linear_gain(0.5)) + 10.0).abs() < 0.1);
        assert!((decibels(linear_gain(0.25)) + 20.0).abs() < 0.1);
        assert_eq!(linear_gain(1.0), 1.0);
        assert_eq!(linear_gain(7.0), 1.0);
    }

    #[test]
    fn catalog_follows_the_playback_link() {
        let mut catalog = Catalog::default();
        catalog.names.insert(59, "alsa_output.usb".into());
        catalog.names.insert(90, "jamesdsp_sink".into());
        catalog
            .sinks
            .insert("jamesdsp_sink".into(), "JamesDSP Sink".into());
        assert_eq!(catalog.linked_to(Some(129)), None);

        catalog.links.insert(7, (129, 90));
        assert_eq!(
            catalog.linked_to(Some(129)).as_deref(),
            Some("jamesdsp_sink")
        );
        assert_eq!(catalog.linked_to(None), None);
        assert_eq!(
            catalog.outputs(),
            vec![Output {
                name: "jamesdsp_sink".into(),
                description: "JamesDSP Sink".into(),
            }]
        );

        catalog.names.insert(61, "jamesdsp_sink".into());
        assert!(
            !catalog.remove(90),
            "the sink stays while another node has its name"
        );
        assert_eq!(
            catalog.sinks.len(),
            1,
            "a sink stays while another node has its name"
        );
        assert!(catalog.remove(61));
        assert!(catalog.sinks.is_empty());
        assert!(catalog.remove(7));
        assert_eq!(catalog.linked_to(Some(129)), None);
        assert!(!catalog.remove(404));
    }
}
