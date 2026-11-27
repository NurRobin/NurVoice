//! What the other side of a gespräch plays: one app, or the whole desktop
//! without NurVoice's own sound; and which apps play.
//!
//! Sound streams of apps are PipeWire nodes of class `Stream/Output/Audio`.
//! The capture stream of a gespräch does not autoconnect; `AppLinks` watches
//! the registry while the gespräch runs and links every output port of every
//! stream it wants to the capture stream's input:
//! - one app: every stream of that app;
//! - the whole desktop: every stream that plays into the recorded output
//!   (the configured one, else the default output, followed when it
//!   changes), except NurVoice's own (its sounds, the player of nurvoice-ui).
//!   Capturing the output's monitor instead would take NurVoice along.
//!
//! A stream that ends takes its links along; one that starts later is
//! linked as soon as it plays into the output. The apps still play to their
//! outputs as before: the links only add a listener. Between gespräche
//! nothing here exists, so an idle daemon gets no PipeWire events.
//!
//! An app is known by `application.name`, else its program, else the node
//! name: two programs of the same kind with different names (a browser and
//! a test player with `application.name=TestCall`) stay apart.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow};
use nurvoice_base::meeting::AudioApp;
use pipewire as pw;
use pw::properties::properties;
use pw::spa::utils::dict::DictRef;
use pw::types::ObjectType;

const APP_STREAM: &str = "Stream/Output/Audio";

/// Programs whose sound never belongs to the other side of a gespräch.
const OWN_PROGRAMS: [&str; 2] = ["nurvoiced", "nurvoice-ui"];

/// Name of the app a stream node belongs to; None for nodes that are no app sound.
fn app_key(props: &DictRef) -> Option<&str> {
    if props.get("media.class") != Some(APP_STREAM) {
        return None;
    }
    ["application.name", "application.process.binary", "node.name"]
        .into_iter()
        .find_map(|k| props.get(k).filter(|v| !v.trim().is_empty()))
}

/// Whether node or client properties name NurVoice: its stream name, the
/// process `me`, or one of its programs.
fn own(props: &DictRef, me: u32) -> bool {
    let pid = |k| props.get(k).and_then(|p| p.parse::<u32>().ok()) == Some(me);
    props.get("application.name") == Some("NurVoice")
        || pid("application.process.id")
        || pid("pipewire.sec.pid")
        || props.get("application.process.binary").is_some_and(|b| OWN_PROGRAMS.contains(&b))
}

/// The program of a client's process, from `pipewire.sec.pid`.
fn program_of(props: &DictRef) -> Option<String> {
    let pid: u32 = props.get("pipewire.sec.pid")?.parse().ok()?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(comm.trim_end().to_string())
}

/// What the capture takes in.
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    /// every stream of this app
    App(String),
    /// every foreign stream that plays into this output; None: the default output
    Desktop { sink: Option<String> },
}

#[derive(Debug)]
struct Node {
    name: String,
    /// `Stream/Output/Audio`
    stream: bool,
    app: Option<String>,
    own: bool,
    client: Option<u32>,
}

#[derive(Debug)]
struct PortInfo {
    node: u32,
    out: bool,
    channel: String,
}

/// The part of the PipeWire graph the links depend on, without PipeWire
/// itself, so the decisions are tested on every system.
#[derive(Debug, Default)]
struct Graph {
    /// this process
    me: u32,
    /// clients that are NurVoice
    own_clients: BTreeSet<u32>,
    nodes: HashMap<u32, Node>,
    ports: HashMap<u32, PortInfo>,
    /// link id -> (output node, input node), every link of the graph
    links: HashMap<u32, (u32, u32)>,
    /// node.name of the default output, from the "default" metadata
    default_sink: Option<String>,
}

/// Where an output channel goes on a stereo capture: left and right by
/// side, the rest (mono, centre) into both; the bass channel stays out.
fn inputs_for(channel: &str, ins: &[(u32, String)]) -> Vec<u32> {
    if ins.len() == 1 {
        return vec![ins[0].0];
    }
    if channel == "LFE" {
        return vec![];
    }
    let find = |c: &str| ins.iter().find(|(_, x)| x == c).map(|(id, _)| *id);
    let side = find(channel).or_else(|| match channel.chars().last() {
        Some('L') => find("FL"),
        Some('R') => find("FR"),
        _ => None,
    });
    side.map_or_else(|| ins.iter().map(|(id, _)| *id).collect(), |id| vec![id])
}

impl Graph {
    fn add_node(&mut self, id: u32, props: &DictRef) {
        self.nodes.insert(
            id,
            Node {
                name: props.get("node.name").unwrap_or("").to_string(),
                stream: props.get("media.class") == Some(APP_STREAM),
                app: app_key(props).map(str::to_string),
                own: own(props, self.me),
                client: props.get("client.id").and_then(|c| c.parse().ok()),
            },
        );
    }

    /// `program`: the name of the client's process (the registry does not
    /// carry it, `program_of` reads it).
    fn add_client(&mut self, id: u32, props: &DictRef, program: Option<&str>) {
        if own(props, self.me) || program.is_some_and(|p| OWN_PROGRAMS.contains(&p)) {
            self.own_clients.insert(id);
        }
    }

    fn add_port(&mut self, id: u32, props: &DictRef) {
        let Some(node) = props.get("node.id").and_then(|n| n.parse().ok()) else { return };
        if props.get("port.monitor") == Some("true") {
            return;
        }
        let out = props.get("port.direction") == Some("out");
        let channel = props.get("audio.channel").unwrap_or("").to_string();
        self.ports.insert(id, PortInfo { node, out, channel });
    }

    fn add_link(&mut self, id: u32, props: &DictRef) {
        let n = |k| props.get(k).and_then(|v| v.parse().ok());
        if let (Some(o), Some(i)) = (n("link.output.node"), n("link.input.node")) {
            self.links.insert(id, (o, i));
        }
    }

    fn removed(&mut self, id: u32) {
        self.nodes.remove(&id);
        self.ports.remove(&id);
        self.links.remove(&id);
        self.own_clients.remove(&id);
    }

    fn node_named(&self, name: &str) -> Option<u32> {
        self.nodes.iter().find(|(_, n)| n.name == name).map(|(id, _)| *id)
    }

    fn foreign_stream(&self, n: &Node) -> bool {
        n.stream && !n.own && !n.client.is_some_and(|c| self.own_clients.contains(&c))
    }

    /// The stream nodes the capture takes in.
    fn sources(&self, pick: &Pick) -> BTreeSet<u32> {
        let target = match pick {
            Pick::App(_) => None,
            Pick::Desktop { sink } => match sink.as_deref().or(self.default_sink.as_deref()).and_then(|s| self.node_named(s)) {
                Some(t) => Some(t),
                None => return BTreeSet::new(),
            },
        };
        let plays_into: std::collections::HashSet<u32> =
            self.links.values().filter(|(_, i)| Some(*i) == target).map(|(o, _)| *o).collect();
        self.nodes
            .iter()
            .filter(|(id, n)| {
                self.foreign_stream(n)
                    && match pick {
                        Pick::App(app) => n.app.as_deref() == Some(app.as_str()),
                        Pick::Desktop { .. } => plays_into.contains(id),
                    }
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// (output port, its node, capture input port) for every link the
    /// capture `capture` (node.name) needs now.
    fn wanted(&self, pick: &Pick, capture: &str) -> Vec<(u32, u32, u32)> {
        let Some(own) = self.node_named(capture) else { return vec![] };
        let mut ins: Vec<(u32, String)> =
            self.ports.iter().filter(|(_, p)| p.node == own && !p.out).map(|(id, p)| (*id, p.channel.clone())).collect();
        ins.sort();
        if ins.is_empty() {
            return vec![];
        }
        let sources = self.sources(pick);
        let mut out: Vec<(u32, u32, u32)> = self
            .ports
            .iter()
            .filter(|(_, p)| p.out && sources.contains(&p.node))
            .flat_map(|(oid, p)| inputs_for(&p.channel, &ins).into_iter().map(move |iid| (*oid, p.node, iid)))
            .collect();
        out.sort();
        out
    }
}

struct State {
    core: pw::core::CoreRc,
    pick: Pick,
    /// node.name of the capture stream
    capture: String,
    graph: Graph,
    /// streams linked in now and their app, for the log
    linked: BTreeMap<u32, String>,
    /// (output port, input port) -> the link, alive while the proxy lives
    links: HashMap<(u32, u32), pw::link::Link>,
}

impl State {
    fn what(&self) -> String {
        match &self.pick {
            Pick::App(app) => app.clone(),
            Pick::Desktop { .. } => "the desktop".into(),
        }
    }

    /// Makes the links match what the graph wants: new ones for streams
    /// that play, none left for streams that went or moved elsewhere.
    fn sync(&mut self) {
        let wanted = self.graph.wanted(&self.pick, &self.capture);
        let keep: std::collections::HashSet<(u32, u32)> = wanted.iter().map(|&(o, _, i)| (o, i)).collect();
        self.links.retain(|k, _| keep.contains(k));
        let Some(own) = self.graph.node_named(&self.capture) else { return };
        for (oid, onode, iid) in wanted {
            if self.links.contains_key(&(oid, iid)) {
                continue;
            }
            let props = properties! {
                "link.output.node" => onode.to_string(),
                "link.output.port" => oid.to_string(),
                "link.input.node" => own.to_string(),
                "link.input.port" => iid.to_string(),
                "object.linger" => "false",
            };
            match self.core.create_object::<pw::link::Link>("link-factory", &props) {
                Ok(link) => {
                    self.links.insert((oid, iid), link);
                }
                Err(e) => log::warn!("gespräch: linking port {oid} for {} failed: {e}", self.what()),
            }
        }
        let now = self.graph.sources(&self.pick);
        self.linked.retain(|id, app| {
            let on = now.contains(id);
            if !on {
                log::info!("gespräch: stream {id} of {app} ended; silence until it plays again");
            }
            on
        });
        for id in now {
            if let std::collections::btree_map::Entry::Vacant(e) = self.linked.entry(id) {
                let app = self.graph.nodes.get(&id).and_then(|n| n.app.clone()).unwrap_or_else(|| id.to_string());
                log::info!("gespräch: stream {id} of {app} appeared");
                e.insert(app);
            }
        }
    }
}

/// While it lives, keeps the capture stream `capture` linked to the streams
/// of `pick`; dropping it removes the links and stops watching.
pub struct AppLinks {
    _registry: pw::registry::RegistryRc,
    _listener: pw::registry::Listener,
    _default: Rc<RefCell<Option<(pw::metadata::Metadata, pw::metadata::MetadataListener)>>>,
    _state: Rc<RefCell<State>>,
}

/// node.name from the value of `default.audio.sink`: `{"name":"..."}`.
fn sink_name(value: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(value).ok()?["name"].as_str().map(str::to_string)
}

impl AppLinks {
    pub fn new(core: &pw::core::CoreRc, pick: Pick, capture: &str) -> Result<Self> {
        let registry = core.get_registry_rc().context("pipewire registry")?;
        let follow_default = pick == Pick::Desktop { sink: None };
        let state = Rc::new(RefCell::new(State {
            core: core.clone(),
            pick,
            capture: capture.to_string(),
            graph: Graph { me: std::process::id(), ..Default::default() },
            linked: BTreeMap::new(),
            links: HashMap::new(),
        }));
        let default: Rc<RefCell<Option<_>>> = Rc::default();
        let (add, remove, meta, reg) = (state.clone(), state.clone(), default.clone(), registry.clone());
        let listener = registry
            .add_listener_local()
            .global(move |g| {
                let Some(props) = g.props else { return };
                let mut s = add.borrow_mut();
                match g.type_ {
                    ObjectType::Node => s.graph.add_node(g.id, props),
                    ObjectType::Port => s.graph.add_port(g.id, props),
                    ObjectType::Link => s.graph.add_link(g.id, props),
                    ObjectType::Client => s.graph.add_client(g.id, props, program_of(props).as_deref()),
                    ObjectType::Metadata if follow_default && props.get("metadata.name") == Some("default") => {
                        drop(s);
                        bind_default(&reg, g, &meta, &add);
                        return;
                    }
                    _ => return,
                }
                s.sync();
            })
            .global_remove(move |id| {
                let mut s = remove.borrow_mut();
                s.graph.removed(id);
                s.sync();
            })
            .register();
        Ok(Self { _registry: registry, _listener: listener, _default: default, _state: state })
    }
}

/// Follows `default.audio.sink` of the "default" metadata.
fn bind_default(
    registry: &pw::registry::RegistryRc,
    global: &pw::registry::GlobalObject<&DictRef>,
    slot: &Rc<RefCell<Option<(pw::metadata::Metadata, pw::metadata::MetadataListener)>>>,
    state: &Rc<RefCell<State>>,
) {
    let metadata: pw::metadata::Metadata = match registry.bind(global) {
        Ok(m) => m,
        Err(e) => {
            log::warn!("gespräch: the default output cannot be followed: {e}");
            return;
        }
    };
    let state = state.clone();
    let listener = metadata
        .add_listener_local()
        .property(move |subject, key, _, value| {
            if subject == pw::core::PW_ID_CORE && key == Some("default.audio.sink") {
                let mut s = state.borrow_mut();
                s.graph.default_sink = value.and_then(sink_name);
                log::info!("gespräch: the desktop is what {} plays", s.graph.default_sink.as_deref().unwrap_or("(no output)"));
                s.sync();
            }
            0
        })
        .register();
    *slot.borrow_mut() = Some((metadata, listener));
}

/// The apps that have a sound stream open, from a short connection of its
/// own (no registry stays bound, so an idle daemon gets no PipeWire events).
pub fn list() -> Result<Vec<AudioApp>> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let apps: Rc<RefCell<BTreeMap<String, AudioApp>>> = Default::default();
    let found = apps.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |g| {
            let Some(props) = g.props else { return };
            if g.type_ != ObjectType::Node || own(props, std::process::id()) {
                return;
            }
            let Some(key) = app_key(props) else { return };
            let mut apps = found.borrow_mut();
            let app = apps.entry(key.to_string()).or_insert_with(|| AudioApp {
                id: key.to_string(),
                name: key.to_string(),
                icon: props.get("application.icon-name").filter(|s| !s.is_empty()).map(str::to_string),
                binary: props.get("application.process.binary").filter(|s| !s.is_empty()).map(str::to_string),
                streams: 0,
            });
            app.streams += 1;
        })
        .register();
    let done = Rc::new(std::cell::Cell::new(false));
    let pending = core.sync(0)?;
    let (done_cb, quit) = (done.clone(), mainloop.clone());
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                done_cb.set(true);
                quit.quit();
            }
        })
        .register();
    // a sound server that does not answer must not hang the caller
    let timer = mainloop.loop_().add_timer({
        let quit = mainloop.clone();
        move |_| quit.quit()
    });
    timer.update_timer(Some(std::time::Duration::from_secs(3)), None).into_result()?;
    mainloop.run();
    if !done.get() {
        return Err(anyhow!("the sound server did not answer"));
    }
    let list = apps.borrow().values().cloned().collect();
    Ok(list)
}

/// From `pactl -f json list sinks`: whether the default sink plays through a
/// loudspeaker. Headphones, headsets and handsets count as no loudspeaker;
/// HDMI, line outputs and unknown ports are unknown.
pub fn default_is_speaker(sinks_json: &[u8], default: &str) -> Option<bool> {
    let list: Vec<serde_json::Value> = serde_json::from_slice(sinks_json).ok()?;
    let sink = list.iter().find(|s| s["name"].as_str() == Some(default.trim()))?;
    let form = sink["properties"]["device.form_factor"].as_str().unwrap_or("");
    match form {
        "headset" | "headphone" | "hands-free" | "handset" => return Some(false),
        "speaker" | "internal" => return Some(true),
        _ => {}
    }
    let active = sink["active_port"].as_str()?;
    let port = sink["ports"].as_array()?.iter().find(|p| p["name"].as_str() == Some(active))?;
    let ty = port["type"].as_str().unwrap_or("").to_ascii_lowercase();
    let name = active.to_ascii_lowercase();
    if ty == "headphones" || ty == "headset" || name.contains("headphone") || name.contains("headset") {
        Some(false)
    } else if ty == "speaker" || name.contains("speaker") {
        Some(true)
    } else {
        None
    }
}

/// Whether the default output is a loudspeaker; asks the sound server
/// through pactl (up to 3 s), so never on the control loop.
pub fn output_is_speaker() -> Option<bool> {
    let run = |args: &[&str]| {
        std::process::Command::new("timeout")
            .arg("3")
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    let default = run(&["pactl", "get-default-sink"])?;
    let sinks = run(&["pactl", "-f", "json", "list", "sinks"])?;
    default_is_speaker(&sinks, &String::from_utf8_lossy(&default))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A graph with a test sink (40), the default output (41), the capture
    /// (50, stereo inputs 51/52) and these streams: (node id, properties,
    /// output channels, the sink it plays into).
    type Stream<'a> = (u32, &'a [(&'a str, &'a str)], &'a [&'a str], u32);

    fn graph(streams: &[Stream]) -> Graph {
        let mut g = Graph { me: 777, ..Default::default() };
        let dict = |kv: &[(&str, &str)]| {
            let mut p = pw::properties::PropertiesBox::new();
            for (k, v) in kv {
                p.insert(*k, *v);
            }
            p
        };
        g.add_client(9, dict(&[("pipewire.sec.pid", "777")]).dict(), None);
        g.add_client(8, dict(&[("pipewire.sec.pid", "12")]).dict(), Some("nurvoice-ui"));
        g.add_client(7, dict(&[("pipewire.sec.pid", "13")]).dict(), Some("firefox"));
        g.add_node(40, dict(&[("node.name", "nv_test_desk"), ("media.class", "Audio/Sink")]).dict());
        g.add_node(41, dict(&[("node.name", "alsa_output.speakers"), ("media.class", "Audio/Sink")]).dict());
        g.add_node(50, dict(&[("node.name", "nurvoice-rec-2"), ("media.class", "Stream/Input/Audio"), ("client.id", "9")]).dict());
        g.add_port(51, dict(&[("node.id", "50"), ("port.direction", "in"), ("audio.channel", "FL")]).dict());
        g.add_port(52, dict(&[("node.id", "50"), ("port.direction", "in"), ("audio.channel", "FR")]).dict());
        let mut link = 1000;
        for (id, props, channels, sink) in streams {
            let mut kv = vec![("media.class", APP_STREAM)];
            kv.extend_from_slice(props);
            g.add_node(*id, dict(&kv).dict());
            for (i, ch) in channels.iter().enumerate() {
                let port = id * 10 + i as u32;
                g.add_port(port, dict(&[("node.id", &id.to_string()), ("port.direction", "out"), ("audio.channel", ch)]).dict());
            }
            link += 1;
            g.add_link(link, dict(&[("link.output.node", &id.to_string()), ("link.input.node", &sink.to_string())]).dict());
        }
        g
    }

    const STEREO: &[&str] = &["FL", "FR"];

    #[test]
    fn the_desktop_takes_every_stream_into_the_output_except_nurvoice() {
        let g = graph(&[
            (60, &[("application.name", "TestCall"), ("client.id", "7")], STEREO, 40),
            (61, &[("application.name", "OtherApp")], &["MONO"], 40),
            (62, &[("application.name", "NurVoice")], STEREO, 40),               // the feedback sounds
            (63, &[("application.name", "Wiedergabe"), ("client.id", "8")], STEREO, 40), // the player of nurvoice-ui
            (64, &[("application.name", "Mine"), ("client.id", "9")], STEREO, 40),       // anything of this process
            (65, &[("application.name", "Music")], STEREO, 41),                  // plays elsewhere
        ]);
        let desk = Pick::Desktop { sink: Some("nv_test_desk".into()) };
        assert_eq!(g.sources(&desk), BTreeSet::from([60, 61]));
        // left to left, right to right, mono into both inputs
        assert_eq!(g.wanted(&desk, "nurvoice-rec-2"), vec![(600, 60, 51), (601, 60, 52), (610, 61, 51), (610, 61, 52)]);
        assert_eq!(g.wanted(&desk, "nurvoice-rec-9"), vec![], "no capture node yet");
        // one app: its streams only, wherever they play
        assert_eq!(g.sources(&Pick::App("Music".into())), BTreeSet::from([65]));
        assert_eq!(g.sources(&Pick::App("NurVoice".into())), BTreeSet::new());
    }

    #[test]
    fn the_desktop_follows_the_default_output_and_moving_streams() {
        let mut g = graph(&[(60, &[("application.name", "A")], STEREO, 40), (65, &[("application.name", "B")], STEREO, 41)]);
        let desk = Pick::Desktop { sink: None };
        assert_eq!(g.sources(&desk), BTreeSet::new(), "default output not known yet");
        g.default_sink = sink_name(r#"{"name":"alsa_output.speakers"}"#);
        assert_eq!(g.sources(&desk), BTreeSet::from([65]));
        g.default_sink = Some("nv_test_desk".into());
        assert_eq!(g.sources(&desk), BTreeSet::from([60]));
        // the stream moves to the other output: its link to this one goes
        let link = *g.links.iter().find(|(_, l)| l.0 == 60).unwrap().0;
        g.removed(link);
        assert_eq!(g.sources(&desk), BTreeSet::new());
        // a stream that starts later counts from its link on
        g.add_node(70, pw::properties::properties! { "media.class" => APP_STREAM, "application.name" => "Late" }.dict());
        assert_eq!(g.sources(&desk), BTreeSet::new());
        g.add_link(2000, pw::properties::properties! { "link.output.node" => "70", "link.input.node" => "40" }.dict());
        assert_eq!(g.sources(&desk), BTreeSet::from([70]));
        g.removed(70);
        assert_eq!(g.sources(&desk), BTreeSet::new());
    }

    #[test]
    fn channels_onto_a_stereo_or_mono_capture() {
        let stereo = [(51, "FL".to_string()), (52, "FR".to_string())];
        assert_eq!(inputs_for("FL", &stereo), vec![51]);
        assert_eq!(inputs_for("RR", &stereo), vec![52]);
        assert_eq!(inputs_for("SL", &stereo), vec![51]);
        assert_eq!(inputs_for("MONO", &stereo), vec![51, 52]);
        assert_eq!(inputs_for("FC", &stereo), vec![51, 52]);
        assert_eq!(inputs_for("LFE", &stereo), Vec::<u32>::new());
        assert_eq!(inputs_for("FR", &[(51, "MONO".to_string())]), vec![51]);
        assert_eq!(sink_name("not json"), None);
    }

    #[test]
    fn loudspeaker_or_headphones_from_the_default_sink() {
        let json = br#"[
            {"name":"alsa_output.pci.analog-stereo","active_port":"analog-output-speaker",
             "properties":{"device.form_factor":"internal"},
             "ports":[{"name":"analog-output-speaker","type":"Speaker"},{"name":"analog-output-headphones","type":"Headphones"}]},
            {"name":"alsa_output.pci.jack","active_port":"analog-output-headphones","properties":{},
             "ports":[{"name":"analog-output-headphones","type":"Headphones"}]},
            {"name":"bluez_output.headset","active_port":"headset-output","properties":{"device.form_factor":"headset"},
             "ports":[{"name":"headset-output","type":"Headset"}]},
            {"name":"alsa_output.hdmi","active_port":"hdmi-output-0","properties":{},
             "ports":[{"name":"hdmi-output-0","type":"HDMI"}]},
            {"name":"usb_speaker","active_port":"analog-output","properties":{"device.form_factor":"speaker"},"ports":[]}
        ]"#;
        assert_eq!(default_is_speaker(json, "alsa_output.pci.analog-stereo\n"), Some(true));
        assert_eq!(default_is_speaker(json, "alsa_output.pci.jack"), Some(false));
        assert_eq!(default_is_speaker(json, "bluez_output.headset"), Some(false));
        assert_eq!(default_is_speaker(json, "alsa_output.hdmi"), None);
        assert_eq!(default_is_speaker(json, "usb_speaker"), Some(true));
        assert_eq!(default_is_speaker(json, "missing"), None);
        assert_eq!(default_is_speaker(b"nope", "x"), None);
    }
}
