//! Dedicated PipeWire thread.
//!
//! ```text
//!     main thread                 pipewire thread
//!     ───────────                 ───────────────
//!     Handle.commands ───────────► pw::channel::Receiver
//!                                    │
//!                                    ▼
//!                                  MainLoop
//!                                    │
//!     bus::Sender<Event> ◄────────── events out
//! ```
//!
//! The PipeWire loop is single-threaded and `!Send`, so it owns its own OS
//! thread. The main thread talks to it via a `pipewire::channel` (an
//! fd-backed queue the loop can poll) for commands, and a [`crate::bus`]
//! sender for events back.
//!
//! Each child module owns one registry-global type and its writes:
//! [`node`], [`device`], [`client`], [`default_meta`], [`volume`],
//! [`monitor`]. `Graph` holds the shared maps, and `Connection` dispatches
//! each global to the matching `bind_*`.
//!
//! The thread outlives any one connection. When PipeWire is not there, or
//! goes away, `run` empties the graph and tries again until it is back.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use libspa::pod::serialize::GenError;
use libspa::utils::dict::DictRef;
use pipewire as pw;
use pw::context::ContextRc;
use pw::core::{CoreRc, PW_ID_CORE};
use pw::main_loop::MainLoopRc;
use pw::node::{Node, NodeListener};
use pw::properties::properties;
use pw::proxy::ProxyListener;
use pw::registry::{GlobalObject, RegistryRc};
use pw::types::ObjectType;

use crate::bus::Sender as BusSender;
use crate::domain::{Stream, StreamKind};
use crate::meter::PeakPool;

mod client;
mod default_meta;
mod device;
mod monitor;
mod node;
mod volume;

/// Errors from the worker thread. Formatted via `{:#}` so the leaf cause
/// stays visible.
#[derive(Debug)]
pub enum Error {
    PwInit {
        stage: &'static str,
        source: pw::Error,
    },
    Serialize {
        what: &'static str,
        source: GenError,
    },
    BuildPod(&'static str),
    UnknownNode(u32),
    DefaultMetaNotBound,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PwInit { stage, .. } => write!(f, "{stage}")?,
            Self::Serialize { what, .. } => write!(f, "serialize {what}")?,
            Self::BuildPod(what) => write!(f, "parse built {what}")?,
            Self::UnknownNode(id) => write!(f, "unknown node {id}")?,
            Self::DefaultMetaNotBound => f.write_str("`default` metadata not bound yet")?,
        }
        if f.alternate() {
            let mut cur = std::error::Error::source(self);
            while let Some(e) = cur {
                write!(f, ": {e}")?;
                cur = e.source();
            }
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PwInit { source, .. } => Some(source),
            Self::Serialize { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Command {
    SetVolume {
        node_id: u32,
        volume: f32,
    },
    SetMute {
        node_id: u32,
        mute: bool,
    },
    SetDefaultSink {
        node_name: String,
    },
    /// Mark a capture device as the system default audio input.
    SetDefaultSource {
        node_name: String,
    },
    /// Pin an application stream to a sink (`Some`) or clear the override
    /// to follow the default (`None`), via the `default` metadata's
    /// `target.object` key under the stream node id.
    SetStreamTarget {
        node_id: u32,
        sink_node_name: Option<String>,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum Event {
    StreamAdded(Stream),
    StreamUpdated(Stream),
    StreamRemoved(u32),
    /// PipeWire answers again after a [`Event::Disconnected`], and its streams
    /// follow.
    Connected,
    /// PipeWire cannot be reached, and none of its streams can. The worker
    /// keeps trying.
    Disconnected,
}

#[derive(Clone)]
pub struct Handle {
    commands: pw::channel::Sender<Command>,
}

impl Handle {
    pub fn send(&self, cmd: Command) {
        // Drop on failure: if the worker thread is gone there's nothing to do.
        let _ = self.commands.send(cmd);
    }
}

// Hard caps that panic loudly if a bounded structure grows past a sane
// threshold, cheaper than chasing a runaway leak after the OOM killer.

/// Hard cap on bound Nodes / Clients. Normal session is well under 100.
pub(crate) const MAX_BOUND_NODES: usize = 1024;
pub(crate) const MAX_BOUND_CLIENTS: usize = 1024;

/// Spawn the PipeWire thread and return the handle its commands go through.
/// The caller owns the handle, so how far it travels is visible in the types
/// rather than being reachable from anywhere.
pub fn init(evt_tx: BusSender<Event>, pool: Arc<PeakPool>) -> Handle {
    let (cmd_tx, cmd_rx) = pw::channel::channel::<Command>();

    let evt_tx_for_thread = evt_tx.clone();
    thread::Builder::new()
        .name("pipewire".into())
        .spawn(move || {
            if let Err(e) = run(cmd_rx, evt_tx_for_thread.clone(), pool) {
                eprintln!("pipewire: {e:#}");
                let _ = evt_tx_for_thread.send(Event::Disconnected);
            }
        })
        .expect("spawn pipewire thread");

    Handle { commands: cmd_tx }
}

// ---------------------------------------------------------------------------
// Shared worker state
// ---------------------------------------------------------------------------

/// Per-node bookkeeping kept alive while the proxy is bound.
///
/// The listeners are hooked into the proxy's own memory and unhook themselves
/// when they drop, so here and in every struct like it they come before the
/// proxy: fields drop in order.
pub(crate) struct Bound {
    // Listeners deregister when dropped, so we hold them.
    pub(crate) _node_listener: NodeListener,
    pub(crate) _proxy_listener: ProxyListener,
    pub(crate) proxy: Node,
    pub(crate) stream: Stream,
    /// Client that owns this Node. Some apps (Spotify) leave Node-level
    /// application.* props empty and only set them on the Client.
    pub(crate) client_id: Option<u32>,
    /// Backing `Device` id (`device.id`). `None` for software-only sinks
    /// (we fall back to Node Props). `Cell` so the Node-info listener can
    /// patch it after bind; the registry global often omits `device.id`.
    pub(crate) device_id: Cell<Option<u32>>,
    /// Route `device` sub-id (`card.profile.device`). Pairs with
    /// `device_id` to identify the active route (the hardware-mixer path).
    pub(crate) route_device: Cell<Option<i32>>,
    /// Capture stream for the UI level meter, torn down with `Bound`.
    /// `None` for unmetered nodes or when stream creation failed
    /// (best-effort, a missing meter doesn't fail the bind).
    pub(crate) _monitor: Option<monitor::MonitorState>,
}

pub(crate) type BoundMap = Rc<RefCell<HashMap<u32, Bound>>>;
pub(crate) type ClientMap = Rc<RefCell<HashMap<u32, client::BoundClient>>>;
pub(crate) type DeviceMap = Rc<RefCell<HashMap<u32, device::BoundDevice>>>;
pub(crate) type DefaultNodeName = Rc<RefCell<Option<String>>>;
pub(crate) type DefaultMetaSlot = Rc<RefCell<Option<default_meta::DefaultMeta>>>;

/// What is bound on the current connection, shared between its listeners and
/// the command handler. Empty while there is no connection.
#[derive(Clone, Default)]
struct Graph {
    bound: BoundMap,
    clients: ClientMap,
    devices: DeviceMap,
    default_name: DefaultNodeName,
    // node.name of the current `default.audio.source`; drives `is_default`
    // on the matching source.
    default_source_name: DefaultNodeName,
    default_meta: DefaultMetaSlot,
    /// Targets set on streams that arrived before the metadata did, by node id.
    waiting_targets: Rc<RefCell<HashMap<u32, Option<String>>>>,
}

impl Graph {
    /// Let go of everything a connection had bound. The proxies have to be gone
    /// before their core is.
    fn clear(&self) {
        // Each map is emptied before what was in it drops, since a listener
        // that runs during the teardown may look at them.
        drop(self.bound.take());
        drop(self.clients.take());
        drop(self.devices.take());
        drop(self.default_meta.take());
        self.default_name.take();
        self.default_source_name.take();
        self.waiting_targets.take();
    }

    /// Bind a new global. One binder per type; each decides what to ignore.
    fn bind(
        &self,
        registry: &RegistryRc,
        obj: &GlobalObject<&DictRef>,
        core: &CoreRc,
        meter_core: &CoreRc,
        pool: &Arc<PeakPool>,
        evt_tx: &BusSender<Event>,
    ) {
        match obj.type_ {
            ObjectType::Client => client::bind_client(
                registry,
                obj,
                Rc::clone(&self.clients),
                Rc::clone(&self.bound),
                evt_tx.clone(),
            ),
            ObjectType::Metadata => {
                default_meta::bind_default_meta(
                    registry,
                    obj,
                    Rc::clone(&self.bound),
                    Rc::clone(&self.default_name),
                    Rc::clone(&self.default_source_name),
                    Rc::clone(&self.default_meta),
                    evt_tx.clone(),
                );
                if self.default_meta.borrow().is_some() {
                    for (node_id, sink_node_name) in self.waiting_targets.take() {
                        let target = Command::SetStreamTarget {
                            node_id,
                            sink_node_name,
                        };
                        self.apply(target, evt_tx);
                    }
                }
            }
            ObjectType::Device => device::bind_device(
                registry,
                obj,
                Rc::clone(&self.devices),
                Rc::clone(&self.bound),
                core,
                evt_tx.clone(),
            ),
            ObjectType::Node => node::bind_node(
                registry,
                obj,
                Rc::clone(&self.bound),
                Rc::clone(&self.clients),
                Rc::clone(&self.devices),
                Rc::clone(&self.default_name),
                Rc::clone(&self.default_source_name),
                meter_core,
                pool,
                evt_tx.clone(),
            ),
            _ => {}
        }
    }

    /// A global is gone from the server.
    fn remove(&self, id: u32, evt_tx: &BusSender<Event>) {
        if self.bound.borrow_mut().remove(&id).is_some() {
            let _ = evt_tx.send(Event::StreamRemoved(id));
        }
        self.waiting_targets.borrow_mut().remove(&id);
        self.clients.borrow_mut().remove(&id);
        self.devices.borrow_mut().remove(&id);
        // `default` metadata going away: drop the proxy and clear cached names
        // so devices fall back to non-default.
        if self
            .default_meta
            .borrow()
            .as_ref()
            .is_some_and(|m| m.id == id)
        {
            *self.default_meta.borrow_mut() = None;
            *self.default_name.borrow_mut() = None;
            *self.default_source_name.borrow_mut() = None;
            default_meta::refresh_default_marks(&self.bound, StreamKind::Sink, &None, evt_tx);
            default_meta::refresh_default_marks(&self.bound, StreamKind::Source, &None, evt_tx);
        }
    }

    /// Carry out one command, reporting what could not be done.
    fn apply(&self, cmd: Command, evt_tx: &BusSender<Event>) {
        let (what, done) = match cmd {
            Command::SetVolume { node_id, volume } => (
                "set volume",
                volume::apply_volume(&self.bound, &self.devices, node_id, volume),
            ),
            Command::SetMute { node_id, mute } => {
                ("set mute", volume::apply_mute(&self.bound, node_id, mute))
            }
            Command::SetDefaultSink { node_name } => (
                "set default sink",
                default_meta::apply_default(
                    &self.default_meta,
                    &self.default_name,
                    &self.bound,
                    StreamKind::Sink,
                    &node_name,
                    evt_tx,
                ),
            ),
            Command::SetDefaultSource { node_name } => (
                "set default source",
                default_meta::apply_default(
                    &self.default_meta,
                    &self.default_source_name,
                    &self.bound,
                    StreamKind::Source,
                    &node_name,
                    evt_tx,
                ),
            ),
            Command::SetStreamTarget {
                node_id,
                sink_node_name,
            } if self.default_meta.borrow().is_none()
                && self.bound.borrow().contains_key(&node_id) =>
            {
                self.waiting_targets
                    .borrow_mut()
                    .insert(node_id, sink_node_name);
                return;
            }
            Command::SetStreamTarget {
                node_id,
                sink_node_name,
            } => (
                "set stream target",
                default_meta::apply_stream_target(
                    &self.default_meta,
                    node_id,
                    sink_node_name.as_deref(),
                ),
            ),
            Command::Shutdown => return,
        };
        if let Err(e) = done {
            eprintln!("pipewire: {what}: {e:#}");
        }
    }
}

/// One session with PipeWire, from the handshake until it drops.
///
/// It takes two connections, one that follows the graph and one that owns the
/// meters' streams. The server stops reading a client while it waits for
/// another to answer on its behalf. When the session manager starts, it
/// configures the meters while the worker binds the metadata it provides. On
/// one connection each would be waiting for the other, unread, and nothing on
/// the desktop could be linked until one of them quit.
///
/// Fields drop in order: a listener before the object it listens to, and the
/// cores, which free what is left, last.
struct Connection {
    _registry_listener: pw::registry::Listener,
    _registry: RegistryRc,
    _core_listeners: [pw::core::Listener; 3],
    _cores: [CoreRc; 2],
}

impl Connection {
    /// Connect and start filling `graph`. `on_answer` runs when PipeWire
    /// answers, ahead of its first global. The loop quits when the connection
    /// is lost.
    fn open(
        main_loop: &MainLoopRc,
        context: &ContextRc,
        graph: &Graph,
        pool: &Arc<PeakPool>,
        evt_tx: &BusSender<Event>,
        on_answer: impl Fn() + 'static,
    ) -> Result<Connection> {
        let core = connect(context)?;
        let meter_core = connect(context)?;
        let core_listeners = [
            core.add_listener_local()
                .info(move |_| on_answer())
                .register(),
            quit_when_lost(&core, main_loop),
            quit_when_lost(&meter_core, main_loop),
        ];
        let registry = core.get_registry_rc().map_err(|source| Error::PwInit {
            stage: "get Registry",
            source,
        })?;

        let registry_weak = registry.downgrade();
        let registry_listener = registry
            .add_listener_local()
            .global({
                let graph = graph.clone();
                let core = core.clone();
                let meter_core = meter_core.clone();
                let pool = Arc::clone(pool);
                let evt_tx = evt_tx.clone();
                move |obj| {
                    if let Some(registry) = registry_weak.upgrade() {
                        graph.bind(&registry, obj, &core, &meter_core, &pool, &evt_tx);
                    }
                }
            })
            .global_remove({
                let graph = graph.clone();
                let evt_tx = evt_tx.clone();
                move |id| graph.remove(id, &evt_tx)
            })
            .register();

        Ok(Connection {
            _registry_listener: registry_listener,
            _registry: registry,
            _core_listeners: core_listeners,
            _cores: [core, meter_core],
        })
    }
}

fn connect(context: &ContextRc) -> Result<CoreRc> {
    let properties = properties! {
        *pw::keys::APP_NAME => "BNK Sound",
        *pw::keys::MEDIA_CATEGORY => "Manager",
    };
    context
        .connect_rc(Some(properties))
        .map_err(|source| Error::PwInit {
            stage: "connect Core",
            source,
        })
}

/// Quit the loop when the connection behind `core` is lost.
fn quit_when_lost(core: &CoreRc, main_loop: &MainLoopRc) -> pw::core::Listener {
    let main_loop = main_loop.downgrade();
    core.add_listener_local()
        .error(move |id, _seq, res, _message| {
            // Errors about one request name its object. Those about the core
            // mean that nothing more will be read from the connection, apart
            // from a request that crossed with the removal of its object.
            let code = io::Error::from_raw_os_error(-res).kind();
            if id == PW_ID_CORE
                && code != io::ErrorKind::NotFound
                && let Some(main_loop) = main_loop.upgrade()
            {
                main_loop.quit();
            }
        })
        .register()
}

/// Pause between two attempts to reach PipeWire. A restart is over well within
/// it, and a failed attempt costs one connect call.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// How long PipeWire gets to answer a new connection before it counts as
/// missing. Its socket can be there without anything reading from it.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

fn run(
    cmd_rx: pw::channel::Receiver<Command>,
    evt_tx: BusSender<Event>,
    pool: Arc<PeakPool>,
) -> Result<()> {
    pw::init();

    let main_loop = MainLoopRc::new(None).map_err(|source| Error::PwInit {
        stage: "create MainLoop",
        source,
    })?;
    let context = ContextRc::new(&main_loop, None).map_err(|source| Error::PwInit {
        stage: "create Context",
        source,
    })?;
    let graph = Graph::default();

    // Attached for the life of the thread, so a shutdown is heard while there
    // is no connection too.
    let shutdown = Rc::new(Cell::new(false));
    let _cmd_recv = cmd_rx.attach(main_loop.loop_(), {
        let main_loop = main_loop.downgrade();
        let shutdown = Rc::clone(&shutdown);
        let graph = graph.clone();
        let evt_tx = evt_tx.clone();
        move |cmd| {
            if cmd == Command::Shutdown {
                shutdown.set(true);
                if let Some(main_loop) = main_loop.upgrade() {
                    main_loop.quit();
                }
            } else {
                graph.apply(cmd, &evt_tx);
            }
        }
    });
    // Whether the connection at hand has been answered, and whether the outage
    // before it was reported. The attempts within one have nothing new to say.
    let answered = Rc::new(Cell::new(false));
    let offline = Rc::new(Cell::new(false));

    // Ends the wait for the next attempt, or the one for an answer.
    let timer = main_loop.loop_().add_timer({
        let main_loop = main_loop.downgrade();
        let answered = Rc::clone(&answered);
        move |_| {
            if !answered.get()
                && let Some(main_loop) = main_loop.upgrade()
            {
                main_loop.quit();
            }
        }
    });
    let run_with_timer = |time: Duration| -> Result<()> {
        timer
            .update_timer(Some(time), None)
            .into_result()
            .map_err(|source| Error::PwInit {
                stage: "arm the timer",
                source: pw::Error::SpaError(source),
            })?;
        main_loop.run();
        Ok(())
    };

    while !shutdown.get() {
        let on_answer = {
            let answered = Rc::clone(&answered);
            let offline = Rc::clone(&offline);
            let evt_tx = evt_tx.clone();
            move || {
                answered.set(true);
                if offline.replace(false) {
                    let _ = evt_tx.send(Event::Connected);
                }
            }
        };
        if let Ok(connection) =
            Connection::open(&main_loop, &context, &graph, &pool, &evt_tx, on_answer)
        {
            run_with_timer(ANSWER_TIMEOUT)?;
            answered.set(false);
            graph.clear();
            drop(connection);
        }
        if shutdown.get() {
            break;
        }
        if !offline.replace(true) {
            let _ = evt_tx.send(Event::Disconnected);
        }
        run_with_timer(RETRY_DELAY)?;
    }

    Ok(())
}
