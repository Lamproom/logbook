//! Watches PipeWire's registry for capture streams and the links that feed
//! them, so the lamp knows who has a microphone open. The graph arrives as
//! registry events on PipeWire's own loop; nothing is polled and no
//! `pw-dump` runs. Capture streams are bound for their info, which names
//! the process behind a pipewire-pulse stream (Chrome, Zoom).

use logbook_core::mic::{Link, Node};
use pipewire as pw;
use pw::spa::utils::result::AsyncSeq;
use pw::types::ObjectType;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::{Mutex, Once};
use std::time::Duration;

static PW_INIT: Once = Once::new();
static DEFAULT_SINK: Mutex<Option<String>> = Mutex::new(None);

/// Initializes libpipewire once per process across watch and capture threads.
pub fn init() {
    PW_INIT.call_once(pw::init);
}

/// Returns the default PipeWire audio sink name learned from the `default`
/// metadata global, if any.
pub fn default_sink() -> Option<String> {
    DEFAULT_SINK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn store_default_sink(sink: Option<String>) {
    *DEFAULT_SINK.lock().unwrap_or_else(|e| e.into_inner()) = sink;
}

/// Parses PipeWire's `default.audio.sink` JSON metadata value (`{"name":"..."}`).
pub fn parse_default_sink_json(value: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(value).ok()?;
    parsed
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The parts of the graph that matter, sent whenever they change.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Graph {
    pub nodes: BTreeMap<u32, Node>,
    pub links: Vec<Link>,
    pub client_pids: HashMap<u32, u32>,
    pub default_sink: Option<String>,
}

#[derive(Default)]
struct Live {
    nodes: BTreeMap<u32, Node>,
    links: BTreeMap<u32, Link>,
    clients: HashMap<u32, u32>,
    default_sink: Option<String>,
    /// Bound capture streams and their info listeners, kept alive. The
    /// listener goes first: dropping it takes its hook off a list inside
    /// the proxy, which the node's drop frees.
    bound: HashMap<u32, (pw::node::NodeListener, pw::node::Node)>,
    /// Bound `default` metadata global and its property listener. Listener
    /// goes first for the same drop-order reason as `bound`.
    metadata_bound: HashMap<u32, (pw::metadata::MetadataListener, pw::metadata::Metadata)>,
    synced: bool,
    last_published: Option<Graph>,
}

impl Live {
    fn is_relevant_node(n: &Node) -> bool {
        n.may_capture() || n.is_mic()
    }

    fn is_relevant_link(&self, l: Link) -> bool {
        self.nodes.get(&l.output).is_some_and(Node::is_mic)
            && self
                .nodes
                .get(&l.input)
                .is_some_and(Node::is_capture_stream)
    }

    fn insert_node(&mut self, id: u32, node: Node) -> bool {
        if !Self::is_relevant_node(&node) {
            return false;
        }
        if self.nodes.get(&id) == Some(&node) {
            return false;
        }
        self.nodes.insert(id, node);
        true
    }

    fn apply_node_info<'a>(
        &mut self,
        id: u32,
        props: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> bool {
        let Some(n) = self.nodes.get_mut(&id) else {
            return false;
        };
        let before = n.clone();
        n.apply(props);
        if !Self::is_relevant_node(n) {
            self.nodes.remove(&id);
            return true;
        }
        *n != before
    }

    fn insert_link(&mut self, id: u32, link: Link) -> bool {
        // Keep all links in case node globals arrive later or flip class.
        let prev = self.links.insert(id, link);
        if prev == Some(link) {
            return false;
        }
        self.is_relevant_link(link) || prev.is_some_and(|p| self.is_relevant_link(p))
    }

    fn insert_client(&mut self, id: u32, pid: u32) -> bool {
        if self.clients.insert(id, pid) == Some(pid) {
            return false;
        }
        self.nodes.values().any(|n| n.client == Some(id))
    }

    fn set_default_sink(&mut self, sink: Option<String>) -> bool {
        if self.default_sink == sink {
            return false;
        }
        self.default_sink = sink.clone();
        store_default_sink(sink);
        true
    }

    fn remove(&mut self, id: u32) -> bool {
        let rm_node = self.nodes.remove(&id).is_some();
        let rm_link = self
            .links
            .remove(&id)
            .is_some_and(|l| self.is_relevant_link(l));
        let rm_client =
            self.clients.remove(&id).is_some() && self.nodes.values().any(|n| n.client == Some(id));
        let rm_meta = self.metadata_bound.remove(&id).is_some() && self.set_default_sink(None);
        self.bound.remove(&id);
        rm_node || rm_link || rm_client || rm_meta
    }

    fn graph(&self) -> Graph {
        let links: Vec<Link> = self
            .links
            .values()
            .copied()
            .filter(|l| self.is_relevant_link(*l))
            .collect();
        let client_pids: HashMap<u32, u32> = self
            .nodes
            .values()
            .filter_map(|n| n.client)
            .filter_map(|cid| self.clients.get(&cid).map(|&pid| (cid, pid)))
            .collect();
        Graph {
            nodes: self.nodes.clone(),
            links,
            client_pids,
            default_sink: self.default_sink.clone(),
        }
    }

    /// Returns the graph to broadcast when initial sync has finished and the
    /// filtered graph differs from the last published one.
    fn take_publish(&mut self) -> Option<Graph> {
        if !self.synced {
            return None;
        }
        let g = self.graph();
        if self.last_published.as_ref() == Some(&g) {
            return None;
        }
        self.last_published = Some(g.clone());
        Some(g)
    }
}

/// Whether a process is PipeWire's pulse server.
fn is_pulse(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .is_ok_and(|c| c.trim_end() == "pipewire-pulse")
}

/// Connects and follows the graph until PipeWire goes away. `send` gets
/// the graph after initial sync and after each relevant change, and `None`
/// when the connection is lost.
fn session(send: &Rc<dyn Fn(Option<Graph>)>) -> Result<(), pw::Error> {
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let live = Rc::new(RefCell::new(Live::default()));
    let pending_sync: Rc<Cell<Option<(AsyncSeq, bool)>>> = Rc::new(Cell::new(None));

    let publish = {
        let live = live.clone();
        let send = send.clone();
        Rc::new(move || {
            let graph = live.borrow_mut().take_publish();
            if let Some(g) = graph {
                send(Some(g));
            }
        })
    };

    let ml = main_loop.downgrade();
    let core_weak = core.downgrade();
    let live_sync = live.clone();
    let publish_sync = publish.clone();
    let pending_sync_cb = pending_sync.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id != pw::core::PW_ID_CORE
                || !pending_sync_cb.get().is_some_and(|(want, _)| want == seq)
            {
                return;
            }
            let Some((_, info_phase)) = pending_sync_cb.take() else {
                return;
            };
            // Wait one extra round-trip after binding initial capture nodes or
            // default metadata so their initial info/property events arrive
            // before the first publish.
            if !info_phase && {
                let l = live_sync.borrow();
                !l.bound.is_empty() || !l.metadata_bound.is_empty()
            } {
                if let Some(core) = core_weak.upgrade() {
                    if let Ok(seq2) = core.sync(0) {
                        pending_sync_cb.set(Some((seq2, true)));
                        return;
                    }
                }
            }
            live_sync.borrow_mut().synced = true;
            publish_sync();
        })
        .error(move |id, _seq, _res, message| {
            if id == pw::core::PW_ID_CORE {
                log!("pipewire: {message}");
                if let Some(ml) = ml.upgrade() {
                    ml.quit();
                }
            }
        })
        .register();

    let reg_weak = registry.downgrade();
    let live_add = live.clone();
    let publish_add = publish.clone();
    let live_rm = live.clone();
    let publish_rm = publish.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |obj| {
            let Some(props) = obj.props.as_ref() else {
                return;
            };
            match obj.type_ {
                ObjectType::Node => {
                    let node = Node::from_props(props.iter());
                    if !Live::is_relevant_node(&node) {
                        return;
                    }
                    let capture = node.may_capture();
                    let changed = live_add.borrow_mut().insert_node(obj.id, node);
                    if capture {
                        if let Some(reg) = reg_weak.upgrade() {
                            if let Ok(proxy) = reg.bind::<pw::node::Node, _>(obj) {
                                let id = obj.id;
                                let live = live_add.clone();
                                let publish = publish_add.clone();
                                let listener = proxy
                                    .add_listener_local()
                                    .info(move |info| {
                                        if let Some(p) = info.props() {
                                            let changed =
                                                live.borrow_mut().apply_node_info(id, p.iter());
                                            if changed {
                                                publish();
                                            }
                                        }
                                    })
                                    .register();
                                live_add.borrow_mut().bound.insert(id, (listener, proxy));
                            }
                        }
                    }
                    if changed {
                        publish_add();
                    }
                }
                ObjectType::Link => {
                    if let Some(l) = Link::from_props(props.iter()) {
                        let changed = live_add.borrow_mut().insert_link(obj.id, l);
                        if changed {
                            publish_add();
                        }
                    }
                }
                ObjectType::Client => {
                    // The pulse server's clients all have its pid; their
                    // streams name the process behind them instead.
                    if let Some(pid) = props
                        .get("pipewire.sec.pid")
                        .and_then(|p| p.parse().ok())
                        .filter(|pid| !is_pulse(*pid))
                    {
                        let changed = live_add.borrow_mut().insert_client(obj.id, pid);
                        if changed {
                            publish_add();
                        }
                    }
                }
                ObjectType::Metadata => {
                    if props.get("metadata.name") != Some("default") {
                        return;
                    }
                    if let Some(reg) = reg_weak.upgrade() {
                        if let Ok(proxy) = reg.bind::<pw::metadata::Metadata, _>(obj) {
                            let live_weak = Rc::downgrade(&live_add);
                            let publish = publish_add.clone();
                            let listener = proxy
                                .add_listener_local()
                                .property(move |subject, key, _type_, value| {
                                    // Subject 0 holds session defaults (`default.audio.sink`).
                                    // Non-zero subjects belong to individual streams/nodes.
                                    if subject != 0 {
                                        return 0;
                                    }
                                    let Some(live) = live_weak.upgrade() else {
                                        return 0;
                                    };
                                    let changed = match key {
                                        None => live.borrow_mut().set_default_sink(None),
                                        Some("default.audio.sink") => {
                                            let sink = value.and_then(parse_default_sink_json);
                                            live.borrow_mut().set_default_sink(sink)
                                        }
                                        _ => false,
                                    };
                                    if changed {
                                        publish();
                                    }
                                    0
                                })
                                .register();
                            live_add
                                .borrow_mut()
                                .metadata_bound
                                .insert(obj.id, (listener, proxy));
                        }
                    }
                }
                _ => {}
            }
        })
        .global_remove(move |id| {
            let changed = live_rm.borrow_mut().remove(id);
            if changed {
                publish_rm();
            }
        })
        .register();

    match core.sync(0) {
        Ok(seq) => pending_sync.set(Some((seq, false))),
        Err(_) => live.borrow_mut().synced = true,
    }

    main_loop.run();
    live.borrow_mut().bound.clear();
    live.borrow_mut().metadata_bound.clear();
    Ok(())
}

/// Follows PipeWire forever on the calling thread, reconnecting after it
/// restarts.
pub fn watch(send: impl Fn(Option<Graph>) + 'static) {
    init();
    let send: Rc<dyn Fn(Option<Graph>)> = Rc::new(send);
    let mut wait = Duration::from_secs(2);
    loop {
        match session(&send) {
            Ok(()) => wait = Duration::from_secs(2),
            Err(e) => log!("pipewire: {e}"),
        }
        store_default_sink(None);
        send(None);
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(props: &[(&str, &str)]) -> Node {
        Node::from_props(props.iter().copied())
    }

    #[test]
    fn filters_nodes_links_clients_and_diffs_info_and_sync() {
        let mut live = Live::default();
        // Unrelated nodes are ignored before insertion.
        assert!(!live.insert_node(1, node(&[("media.class", "Audio/Sink")])));
        assert!(!live.insert_node(2, node(&[("media.class", "Stream/Output/Audio")])));
        assert!(!live.insert_node(3, node(&[("media.class", "Video/Source")])));
        assert!(!live.insert_node(4, node(&[("media.class", "Stream/Input/Audio/Internal")])));
        assert!(live.nodes.is_empty());

        // Relevant mic and capture nodes are kept, and nothing publishes before sync.
        assert!(live.insert_node(
            10,
            node(&[("media.class", "Audio/Source"), ("node.name", "mic")])
        ));
        assert!(live.insert_node(
            20,
            node(&[
                ("media.class", "Stream/Input/Audio"),
                ("application.name", "chrome"),
                ("client.id", "100"),
            ])
        ));
        // An empty-class node that later reveals itself to be playback.
        assert!(live.insert_node(30, node(&[("node.name", "maybe-filter")])));
        assert!(live.take_publish().is_none());

        // Unrelated link and client do not trigger updates or enter the graph.
        assert!(!live.insert_link(
            50,
            Link {
                output: 1,
                input: 2
            }
        ));
        assert!(!live.insert_client(999, 5555));
        assert!(live.insert_link(
            51,
            Link {
                output: 10,
                input: 20
            }
        ));
        assert!(live.insert_client(100, 4242));

        // Info flipping node 30 to Stream/Output/Audio drops it before initial publish.
        assert!(live.apply_node_info(30, [("media.class", "Stream/Output/Audio")]));
        assert!(!live.nodes.contains_key(&30));

        // Sync enables a single initial publish with only filtered nodes, links, and clients.
        live.synced = true;
        let first = live.take_publish().expect("initial publish after sync");
        assert_eq!(first.nodes.len(), 2);
        assert_eq!(
            first.links,
            vec![Link {
                output: 10,
                input: 20
            }]
        );
        assert_eq!(first.client_pids, HashMap::from([(100, 4242)]));
        assert!(live.take_publish().is_none());

        // Unrelated or identical info updates do not report a change or republish.
        assert!(!live.apply_node_info(20, [("node.latency", "256/48000")]));
        assert!(!live.apply_node_info(20, [("application.name", "chrome")]));
        assert!(live.take_publish().is_none());

        // Real info change publishes once.
        assert!(live.apply_node_info(20, [("application.process.binary", "chrome")]));
        let second = live.take_publish().expect("binary change publishes");
        assert_eq!(second.nodes[&20].binary, "chrome");
        assert!(live.take_publish().is_none());

        // Removing unrelated link or client does not report a change.
        assert!(!live.remove(50));
        assert!(!live.remove(999));

        // Marking the capture stream as a monitor drops the link from the published graph.
        assert!(live.apply_node_info(20, [("stream.monitor", "true")]));
        let third = live.take_publish().expect("monitor flag change publishes");
        assert!(third.links.is_empty());

        // Removing the tracked node reports a change and cleans up.
        assert!(live.remove(20));
        let fourth = live.take_publish().expect("node removal publishes");
        assert!(!fourth.nodes.contains_key(&20));
        assert!(fourth.client_pids.is_empty());
    }

    #[test]
    fn parses_default_sink_metadata_and_tracks_updates() {
        assert_eq!(
            parse_default_sink_json(
                r#"{"name":"alsa_output.usb-Focusrite_Scarlett_Solo_4th_Gen.HiFi__Line1__sink"}"#
            )
            .as_deref(),
            Some("alsa_output.usb-Focusrite_Scarlett_Solo_4th_Gen.HiFi__Line1__sink")
        );
        assert_eq!(parse_default_sink_json(r#"{"name":"  "}"#), None);
        assert_eq!(parse_default_sink_json(r#"{"other":"x"}"#), None);
        assert_eq!(parse_default_sink_json("not json"), None);

        let mut live = Live {
            synced: true,
            ..Default::default()
        };
        assert!(live.set_default_sink(Some("sink-a".into())));
        assert!(!live.set_default_sink(Some("sink-a".into())));
        assert_eq!(default_sink().as_deref(), Some("sink-a"));
        let g = live.take_publish().unwrap();
        assert_eq!(g.default_sink.as_deref(), Some("sink-a"));
        assert!(live.set_default_sink(None));
        assert_eq!(default_sink(), None);
        let g2 = live.take_publish().unwrap();
        assert_eq!(g2.default_sink, None);
    }
}
