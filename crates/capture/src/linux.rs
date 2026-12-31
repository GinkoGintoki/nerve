//! PipeWire: a recording stream of our own, connected to every program that
//! plays something, except Nerve. (Recording the speakers instead would
//! include Nerve, and with it everyone in the call.)
//!
//! Several programs connected to one input are mixed by PipeWire.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use pipewire as pw;
use pw::link::Link;
use pw::node::{Node, NodeListener};
use pw::properties::properties;
use pw::spa::param::ParamType;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Value};
use pw::spa::utils::dict::DictRef;
use pw::spa::utils::{Direction, SpaTypes};
use pw::stream::{StreamBox, StreamFlags};
use pw::types::ObjectType;

use crate::RATE;
use crate::sound::Part;

/// Record until `stopped`. `on_sound` gets whatever came in, every 20 ms at
/// the latest, or nothing.
pub fn record(
    _everyone: Part,
    stopped: &AtomicBool,
    on_open: &mut dyn FnMut(),
    on_sound: &mut dyn FnMut(&[i16]),
) -> anyhow::Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context
        .connect_rc(None)
        .context("the computer's sound needs PipeWire, which isn't running")?;
    let lost = Rc::new(RefCell::new(None));
    let _core_listener = core
        .add_listener_local()
        .error({
            let lost = lost.clone();
            move |id, _, _, message| {
                // Others are about single objects, e.g. a program that quit
                // while being connected.
                if id == pw::core::PW_ID_CORE {
                    *lost.borrow_mut() = Some(message.to_owned());
                }
            }
        })
        .register();

    let registry = core.get_registry_rc()?;
    let players = Rc::new(RefCell::new(Players::default()));
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (players, registry) = (players.clone(), registry.downgrade());
            move |object| {
                let Some(props) = object.props else { return };
                match object.type_ {
                    ObjectType::Client => players.borrow_mut().client(object.id, props),
                    ObjectType::Port => players.borrow_mut().port(object.id, props),
                    ObjectType::Node if props.get("media.class") == Some("Stream/Output/Audio") => {
                        let Some(registry) = registry.upgrade() else {
                            return;
                        };
                        // Which process it belongs to is only in its details.
                        let Ok(node) = registry.bind::<Node, _>(object) else {
                            return;
                        };
                        let (id, details) = (object.id, players.clone());
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                if let Some(props) = info.props() {
                                    details.borrow_mut().details(id, props);
                                }
                            })
                            .register();
                        let mut players = players.borrow_mut();
                        players.nodes.insert(id, (node, listener));
                    }
                    _ => {}
                }
            }
        })
        .global_remove({
            let players = players.clone();
            move |id| {
                // Dropped after the borrow ends: that may call us back.
                let gone = players.borrow_mut().remove(id);
                drop(gone);
            }
        })
        .register();

    let recorded = Rc::new(RefCell::new(Vec::<i16>::new()));
    let stream = StreamBox::new(
        &core,
        "nerve-computer-sound",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Production",
            *pw::keys::NODE_NAME => "nerve-computer-sound",
            // At least every 20 ms.
            *pw::keys::NODE_LATENCY => "960/48000",
        },
    )?;
    let _stream_listener = stream
        .add_local_listener_with_user_data(recorded.clone())
        .process(|stream, recorded| {
            while let Some(mut buffer) = stream.dequeue_buffer() {
                let Some(data) = buffer.datas_mut().first_mut() else {
                    continue;
                };
                let from = data.chunk().offset() as usize;
                let to = from + data.chunk().size() as usize;
                if let Some(bytes) = data.data().and_then(|d| d.get(from..to)) {
                    let samples = bytes.chunks_exact(2);
                    let samples = samples.map(|b| i16::from_le_bytes([b[0], b[1]]));
                    recorded.borrow_mut().extend(samples);
                }
            }
        })
        .register()?;
    let format = stereo_format()?;
    let format = Pod::from_bytes(&format).context("describing the sound format")?;
    // Without AUTOCONNECT nothing (like the microphone) gets connected to it.
    stream.connect(
        Direction::Input,
        None,
        StreamFlags::MAP_BUFFERS,
        &mut [format],
    )?;
    on_open();

    while !stopped.load(Ordering::Relaxed) {
        let timeout = pw::loop_::Timeout::Finite(Duration::from_millis(20));
        if main_loop.loop_().iterate(timeout) < 0 {
            bail!("PipeWire stopped");
        }
        if let Some(why) = lost.borrow_mut().take() {
            return Err(anyhow!("PipeWire: {why}"));
        }
        // Looked up first: the loop below changes `players`.
        let missing = players.borrow().missing(stream.node_id());
        for (from, to) in missing {
            let link = core.create_object::<Link>(
                "link-factory",
                &properties! {
                    "link.output.port" => from.to_string(),
                    "link.input.port" => to.to_string(),
                },
            )?;
            players.borrow_mut().links.insert((from, to), link);
        }
        let sound = std::mem::take(&mut *recorded.borrow_mut());
        on_sound(&sound);
    }
    Ok(())
}

/// What plays sound, and how it's connected to us.
#[derive(Default)]
struct Players {
    /// PipeWire's connections that belong to this very process.
    our_clients: Vec<u32>,
    /// Programs playing something, kept to hear about their details.
    nodes: HashMap<u32, (Node, NodeListener)>,
    /// Those of them to record.
    wanted: Vec<u32>,
    ports: HashMap<u32, Port>,
    /// By the ports they connect.
    links: HashMap<(u32, u32), Link>,
}

struct Port {
    node: u32,
    output: bool,
    /// "FL", "FR", "MONO", …
    channel: String,
}

impl Players {
    fn client(&mut self, id: u32, props: &DictRef) {
        if is_us(props.get("pipewire.sec.pid")) {
            self.our_clients.push(id);
        }
    }

    fn port(&mut self, id: u32, props: &DictRef) {
        let Some(node) = props.get("node.id").and_then(|n| n.parse().ok()) else {
            return;
        };
        let port = Port {
            node,
            output: props.get("port.direction") == Some("out"),
            channel: props.get("audio.channel").unwrap_or_default().to_owned(),
        };
        self.ports.insert(id, port);
    }

    /// Details of a program playing something arrived or changed.
    fn details(&mut self, node: u32, props: &DictRef) {
        let client = props.get("client.id").and_then(|c| c.parse().ok());
        let ours = is_us(props.get("application.process.id"))
            || client.is_some_and(|c| self.our_clients.contains(&c));
        // Effects and virtual devices pass on what other programs play;
        // recording them too would double it.
        let passes_on = props.get("node.link-group").is_some();
        let wanted = !ours && !passes_on;
        if wanted && !self.wanted.contains(&node) {
            log::info!(
                "recording {}",
                props.get("node.name").unwrap_or("a program")
            );
            self.wanted.push(node);
        }
    }

    /// Returns what has to be dropped once `self` isn't borrowed any more.
    fn remove(&mut self, id: u32) -> impl Sized + use<> {
        self.our_clients.retain(|c| *c != id);
        self.wanted.retain(|n| *n != id);
        self.ports.remove(&id);
        let links = self
            .links
            .extract_if(|(from, to), _| *from == id || *to == id);
        (links.collect::<Vec<_>>(), self.nodes.remove(&id))
    }

    /// The pairs of ports (theirs, ours) still to be connected.
    fn missing(&self, our_node: u32) -> Vec<(u32, u32)> {
        let ours = self.ports.iter().filter(|(_, p)| p.node == our_node);
        let ours: Vec<_> = ours.filter(|(_, p)| !p.output).collect();
        let theirs = self.ports.iter().filter(|(_, p)| p.output);
        let theirs = theirs.filter(|(_, p)| self.wanted.contains(&p.node));
        theirs
            .flat_map(|(from, theirs)| {
                let to = ours
                    .iter()
                    .filter(|(_, p)| goes(&theirs.channel, &p.channel));
                to.map(|(to, _)| (*from, **to))
            })
            .filter(|pair| !self.links.contains_key(pair))
            .collect()
    }
}

fn is_us(pid: Option<&str>) -> bool {
    pid.and_then(|p| p.parse().ok()) == Some(std::process::id())
}

/// Whether a program's channel belongs to our left or right one.
fn goes(theirs: &str, ours: &str) -> bool {
    match theirs {
        // Deep rumble has no side, and is too much for stereo.
        "LFE" => false,
        // Front, side and rear left; the same for the right.
        "FL" | "SL" | "RL" | "FLC" => ours == "FL",
        "FR" | "SR" | "RR" | "FRC" => ours == "FR",
        // Mono, centre, and anything unknown.
        _ => true,
    }
}

/// 16-bit stereo at 48 kHz, the way PipeWire wants to be told.
fn stereo_format() -> anyhow::Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(RATE);
    info.set_channels(2);
    let mut sides = [0; MAX_CHANNELS];
    sides[0] = pw::spa::sys::SPA_AUDIO_CHANNEL_FL;
    sides[1] = pw::spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(sides);
    let object = Value::Object(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    let (bytes, _) = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &object)
        .map_err(|e| anyhow!("describing the sound format: {e:?}"))?;
    Ok(bytes.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_channel_finds_its_side() {
        let sides = |channel| (goes(channel, "FL"), goes(channel, "FR"));
        assert_eq!(sides("FL"), (true, false));
        assert_eq!(sides("RR"), (false, true));
        assert_eq!(sides("MONO"), (true, true));
        assert_eq!(sides("LFE"), (false, false));
    }

    #[test]
    fn only_wanted_programs_get_connected_once() {
        let port = |node, output, channel: &str| Port {
            node,
            output,
            channel: channel.into(),
        };
        let players = Players {
            wanted: vec![7],
            ports: HashMap::from([
                (1, port(5, false, "FL")),
                (2, port(5, false, "FR")),
                (3, port(7, true, "FL")),
                (4, port(7, true, "FR")),
                // Nerve itself.
                (6, port(8, true, "FL")),
            ]),
            ..Default::default()
        };
        let mut pairs = players.missing(5);
        pairs.sort();
        assert_eq!(pairs, [(3, 1), (4, 2)]);
    }
}
