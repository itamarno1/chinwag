//! App and desktop audio through PipeWire.
//!
//! chinwag creates its own capture node and links other programs' playback
//! streams into it (PipeWire mixes everything linked to one port). "Desktop
//! audio" links every playback stream except chinwag's own (the voice call),
//! so viewers don't hear the call twice; "app audio" links only the streams
//! of one program. Streams that start later are linked as they appear.

use crate::audio::{AudioRing, AudioSource, RATE};
use pipewire as pw;
use pw::spa;
use pw::types::ObjectType;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioTarget {
    /// Everything that plays, except chinwag itself.
    Desktop,
    /// Every playback stream of the program with this name.
    App(String),
}

/// A program that has a playback stream right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioApp {
    pub name: String,
    /// How many playback streams it has open.
    pub streams: usize,
}

const PLAYBACK_CLASS: &str = "Stream/Output/Audio";

/// Name of a playback stream's program, from its properties.
fn app_name(props: &spa::utils::dict::DictRef) -> String {
    props
        .get("application.name")
        .or_else(|| props.get("application.process.binary"))
        .or_else(|| props.get("node.name"))
        .unwrap_or("Unknown")
        .to_string()
}

/// True for a client (connection) made by this process. Registry entries
/// for nodes don't carry the process ID, but they name their client.
fn is_own_client(props: &spa::utils::dict::DictRef) -> bool {
    let me = Some(std::process::id());
    ["pipewire.sec.pid", "application.process.id"].iter().any(|k| props.get(k).and_then(|p| p.parse().ok()) == me)
}

fn client_of(props: &spa::utils::dict::DictRef) -> Option<u32> {
    props.get("client.id").and_then(|c| c.parse().ok())
}

fn roundtrip(mainloop: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> Result<(), String> {
    let done = Rc::new(std::cell::Cell::new(false));
    let pending = core.sync(0).map_err(|e| e.to_string())?;
    let (d, ml) = (done.clone(), mainloop.clone());
    let _listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                d.set(true);
                ml.quit();
            }
        })
        .register();
    while !done.get() {
        mainloop.run();
    }
    Ok(())
}

/// Lists programs that are playing (or have a playback stream open).
pub fn list_audio_apps() -> Result<Vec<AudioApp>, String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
    let core = context.connect_rc(None).map_err(|e| format!("PipeWire isn't running ({e})"))?;
    let registry = core.get_registry_rc().map_err(|e| e.to_string())?;
    let apps: Rc<RefCell<BTreeMap<String, usize>>> = Rc::default();
    let own: Rc<RefCell<HashSet<u32>>> = Rc::default();
    let (a, o) = (apps.clone(), own.clone());
    let _listener = registry
        .add_listener_local()
        .global(move |g| {
            let Some(props) = g.props else { return };
            if g.type_ == ObjectType::Client && is_own_client(props) {
                o.borrow_mut().insert(g.id);
            }
            if g.type_ == ObjectType::Node
                && props.get("media.class") == Some(PLAYBACK_CLASS)
                && !client_of(props).is_some_and(|c| o.borrow().contains(&c))
            {
                *a.borrow_mut().entry(app_name(props)).or_default() += 1;
            }
        })
        .register();
    roundtrip(&mainloop, &core)?;
    let list = apps.borrow().iter().map(|(name, n)| AudioApp { name: name.clone(), streams: *n }).collect();
    Ok(list)
}

/// Captures audio for a stream until dropped.
pub struct AudioCapture {
    ring: Arc<AudioRing>,
    problem: Arc<Mutex<Option<String>>>,
    quit: Option<pw::channel::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        if let Some(q) = self.quit.take() {
            let _ = q.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl AudioSource for AudioCapture {
    fn read(&mut self, out: &mut [f32]) -> bool {
        self.ring.pop_frame(out)
    }

    fn problem(&self) -> Option<String> {
        crate::lock(&self.problem).clone()
    }
}

impl AudioCapture {
    /// Starts capturing; returns once the capture node exists.
    pub fn start(target: AudioTarget) -> Result<AudioCapture, String> {
        let ring = Arc::new(AudioRing::default());
        let problem: Arc<Mutex<Option<String>>> = Arc::default();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let (r, p) = (ring.clone(), problem.clone());
        let thread = std::thread::Builder::new()
            .name("chinwag-stream-audio".into())
            .spawn(move || {
                let ready = ready_tx.clone();
                if let Err(e) = run(target, r, p.clone(), quit_rx, ready_tx) {
                    tracing::warn!("stream audio capture: {e}");
                    *crate::lock(&p) = Some(format!("Stream audio stopped: {e}"));
                    let _ = ready.send(Err(e));
                }
            })
            .map_err(|e| e.to_string())?;
        let cap = AudioCapture { ring, problem, quit: Some(quit_tx), thread: Some(thread) };
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(cap),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("PipeWire didn't answer".into()),
        }
    }
}

struct Port {
    node: u32,
    output: bool,
    channel: String,
}

#[derive(Default)]
struct Graph {
    /// Playback streams we want: node id -> app name.
    sources: HashMap<u32, String>,
    ports: HashMap<u32, Port>,
    /// Our capture node.
    own_node: Option<u32>,
    /// PipeWire clients of this process (our voice playback among them).
    own_clients: HashSet<u32>,
    links: HashMap<(u32, u32), pw::link::Link>,
}

/// Which of our two input channels a source channel goes to.
fn channel_matches(src: &str, dst: &str) -> bool {
    match src {
        "FL" | "RL" | "SL" | "FLC" => dst == "FL",
        "FR" | "RR" | "SR" | "FRC" => dst == "FR",
        _ => true, // MONO, FC, LFE, unknown: both sides
    }
}

impl Graph {
    /// Links every wanted output port to our matching input ports.
    fn relink(&mut self, core: &pw::core::CoreRc) {
        let Some(own) = self.own_node else { return };
        let inputs: Vec<(u32, String)> = self
            .ports
            .iter()
            .filter(|(_, p)| p.node == own && !p.output)
            .map(|(id, p)| (*id, p.channel.clone()))
            .collect();
        let outputs: Vec<(u32, u32, String)> = self
            .ports
            .iter()
            .filter(|(_, p)| p.output && self.sources.contains_key(&p.node))
            .map(|(id, p)| (*id, p.node, p.channel.clone()))
            .collect();
        for (out_port, out_node, ch) in &outputs {
            for (in_port, in_ch) in &inputs {
                if !channel_matches(ch, in_ch) || self.links.contains_key(&(*out_port, *in_port)) {
                    continue;
                }
                let mut props = pw::properties::PropertiesBox::new();
                props.insert("link.output.node", out_node.to_string());
                props.insert("link.output.port", out_port.to_string());
                props.insert("link.input.node", own.to_string());
                props.insert("link.input.port", in_port.to_string());
                // The link goes away with us.
                props.insert("object.linger", "false");
                match core.create_object::<pw::link::Link>("link-factory", &props) {
                    Ok(link) => {
                        tracing::debug!(out_port, in_port, "linked stream audio");
                        self.links.insert((*out_port, *in_port), link);
                    }
                    Err(e) => tracing::warn!("could not link stream audio: {e}"),
                }
            }
        }
    }

    fn remove(&mut self, id: u32) {
        self.sources.remove(&id);
        self.ports.remove(&id);
        self.links.retain(|(o, i), _| *o != id && *i != id);
    }
}

fn run(
    target: AudioTarget,
    ring: Arc<AudioRing>,
    problem: Arc<Mutex<Option<String>>>,
    quit: pw::channel::Receiver<()>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
    let core = context.connect_rc(None).map_err(|e| format!("PipeWire isn't running ({e})"))?;
    let registry = core.get_registry_rc().map_err(|e| e.to_string())?;

    let node_name = format!("chinwag-stream-audio-{}", std::process::id());
    let stream = pw::stream::StreamBox::new(
        &core,
        "chinwag stream audio",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_NAME => node_name.as_str(),
            *pw::keys::NODE_DESCRIPTION => "chinwag stream audio",
            // We link it ourselves; keep the session manager from adding the mic.
            "node.autoconnect" => "false",
        },
    )
    .map_err(|e| e.to_string())?;

    let graph: Rc<RefCell<Graph>> = Rc::default();
    let (g, c, own_name) = (graph.clone(), core.clone(), node_name.clone());
    let _reg = registry
        .add_listener_local()
        .global(move |obj| {
            let Some(props) = obj.props else { return };
            let mut graph = g.borrow_mut();
            match obj.type_ {
                ObjectType::Client => {
                    if is_own_client(props) {
                        graph.own_clients.insert(obj.id);
                    }
                    return;
                }
                ObjectType::Node => {
                    let own_client = client_of(props).is_some_and(|c| graph.own_clients.contains(&c));
                    if props.get("node.name") == Some(own_name.as_str()) {
                        graph.own_node = Some(obj.id);
                    } else if props.get("media.class") == Some(PLAYBACK_CLASS) && !own_client {
                        let name = app_name(props);
                        let wanted = match &target {
                            AudioTarget::Desktop => true,
                            AudioTarget::App(app) => name == *app,
                        };
                        if wanted {
                            tracing::info!(app = %name, node = obj.id, "stream audio source");
                            graph.sources.insert(obj.id, name);
                        }
                    } else {
                        return;
                    }
                }
                ObjectType::Port => {
                    if props.get("port.monitor") == Some("true") {
                        return;
                    }
                    let Some(node) = props.get("node.id").and_then(|n| n.parse().ok()) else { return };
                    let output = props.get("port.direction") == Some("out");
                    let channel = props.get("audio.channel").unwrap_or("MONO").to_string();
                    graph.ports.insert(obj.id, Port { node, output, channel });
                }
                _ => return,
            }
            graph.relink(&c);
        })
        .global_remove({
            let g = graph.clone();
            move |id| g.borrow_mut().remove(id)
        })
        .register();

    let ml = mainloop.clone();
    let ready_state = RefCell::new(Some(ready));
    let _listener = stream
        .add_local_listener_with_user_data(ring)
        .state_changed(move |_, _, old, new| {
            tracing::info!(?old, ?new, "stream audio capture state");
            match new {
                pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming => {
                    if let Some(tx) = ready_state.borrow_mut().take() {
                        let _ = tx.send(Ok(()));
                    }
                }
                pw::stream::StreamState::Error(e) => {
                    *crate::lock(&problem) = Some(format!("Stream audio stopped: {e}"));
                    if let Some(tx) = ready_state.borrow_mut().take() {
                        let _ = tx.send(Err(e));
                    }
                    ml.quit();
                }
                _ => {}
            }
        })
        .process(|stream, ring| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
            let Some(bytes) = data.data() else { return };
            let Some(bytes) = bytes.get(offset..offset + size) else { return };
            let samples: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            ring.push(&samples);
        })
        .register()
        .map_err(|e| e.to_string())?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(2);
    let mut position = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes: Vec<u8> =
        spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
            .map_err(|e| format!("{e:?}"))?
            .0
            .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or("bad audio format")?];
    stream
        .connect(spa::utils::Direction::Input, None, pw::stream::StreamFlags::MAP_BUFFERS, &mut params)
        .map_err(|e| e.to_string())?;

    let ml = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |_| ml.quit());
    mainloop.run();
    // Unlink before the stream goes away.
    graph.borrow_mut().links.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captures a playing program: set CHINWAG_TEST_APP to its name and run
    /// with `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_capture_app() {
        let apps = list_audio_apps().unwrap();
        println!("apps: {apps:?}");
        let app = std::env::var("CHINWAG_TEST_APP").unwrap();
        let mut cap = AudioCapture::start(AudioTarget::App(app)).unwrap();
        let mut frame = vec![0f32; crate::audio::FRAME_SAMPLES];
        let (mut frames, mut peak) = (0, 0f32);
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(20));
            while cap.read(&mut frame) {
                frames += 1;
                peak = frame.iter().fold(peak, |m, s| m.max(s.abs()));
            }
        }
        println!("frames: {frames}, peak: {peak}, problem: {:?}", cap.problem());
        assert!(frames > 50 && peak > 0.05);
    }

    #[test]
    fn channels_map_to_left_right_or_both() {
        assert!(channel_matches("FL", "FL") && !channel_matches("FL", "FR"));
        assert!(channel_matches("RR", "FR") && !channel_matches("RR", "FL"));
        assert!(channel_matches("MONO", "FL") && channel_matches("MONO", "FR"));
        assert!(channel_matches("FC", "FR"));
    }
}
