//! The worker against a real PipeWire.
//!
//! The daemon is a private one, with its socket and configuration in a scratch
//! directory. Its one device is a null sink, and the session manager runs with
//! its hardware monitors off, so no sound card is opened and the desktop's own
//! audio is left alone.
//!
//! Ignored by default, since a machine without the daemons has no business
//! failing cargo test. Run them with make test-pipewire.

use std::fs;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bnksound::bus::{self, Receiver};
use bnksound::domain::{Stream, StreamKind};
use bnksound::meter::PeakPool;
use bnksound::pipewire_worker::{self, Command, Event, Handle};
use bnksound::state::{self, App, Message};

/// How long to wait for something the daemons or the worker have to do.
const PATIENCE: Duration = Duration::from_secs(10);

const SINK: &str = "bnksound-test-sink";

const PIPEWIRE_CONF: &str = r#"
context.objects = [
    { factory = adapter
        args = {
            factory.name = support.null-audio-sink
            node.name = "bnksound-test-sink"
            media.class = Audio/Sink
            audio.position = [ FL FR ]
        }
    }
]
"#;

const WIREPLUMBER_CONF: &str = r#"
wireplumber.profiles = {
    main = {
        hardware.audio = disabled
        hardware.bluetooth = disabled
        hardware.video-capture = disabled
        support.reserve-device = disabled
        support.portal-permissionstore = disabled
        support.logind = disabled
        support.modem-manager = disabled
    }
}
"#;

/// Names the private session to a test that is running inside one.
const HOME_VAR: &str = "BNKSOUND_TEST_SESSION";

/// The directory a private session lives in.
struct Session(PathBuf);

impl Session {
    /// Run `body` in a session of its own. PipeWire is found through the
    /// environment, which a process should not change under itself, so the test
    /// called `test` is started again in a child that has the right one.
    fn run(test: &str, body: impl FnOnce(&Session)) {
        if let Some(dir) = std::env::var_os(HOME_VAR) {
            let session = Session(dir.into());
            body(&session);
            fs::write(session.0.join("done"), "").unwrap();
            return;
        }
        let dir = std::env::temp_dir().join(format!("bnksound-{}-{test}", std::process::id()));
        for (file, text) in [
            ("pipewire/pipewire.conf.d/test.conf", PIPEWIRE_CONF),
            ("wireplumber/wireplumber.conf.d/test.conf", WIREPLUMBER_CONF),
        ] {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        // Two channels of a level the meters can hear.
        fs::write(dir.join("tone"), 0.25_f32.to_le_bytes().repeat(48_000 * 60)).unwrap();

        let status = Process::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored", "--nocapture"])
            .env(HOME_VAR, &dir)
            .env("XDG_RUNTIME_DIR", &dir)
            .env("XDG_CONFIG_HOME", &dir)
            .env("XDG_STATE_HOME", &dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env_remove("PIPEWIRE_RUNTIME_DIR")
            .env_remove("PIPEWIRE_REMOTE")
            .status()
            .unwrap();
        // A name that matches no test is a success to the child.
        let done = dir.join("done").exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(status.success() && done, "{test} failed in its session");
    }

    /// Start the daemon and wait until it can be connected to.
    fn pipewire(&self) -> Running {
        let socket = self.0.join("pipewire-0");
        let _ = fs::remove_file(&socket);
        let daemon = Running::start(&mut Process::new("pipewire"));
        wait_until("socket", || socket.exists());
        daemon
    }

    /// An app playing into the sink.
    fn player(&self) -> Running {
        Running::start(
            Process::new("pw-cat")
                .args(["--playback", "--raw", "--format", "f32", "--channels", "2"])
                .args(["--rate", "48000", "--target", SINK])
                .arg(tone(&self.0)),
        )
    }
}

fn tone(dir: &Path) -> PathBuf {
    dir.join("tone")
}

/// A program that is killed when this goes out of scope.
struct Running(Child);

impl Running {
    fn start(program: &mut Process) -> Running {
        let child = program
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("start {program:?}: {e}"));
        Running(child)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn worker() -> (Handle, Receiver<Event>, Arc<PeakPool>) {
    let (tx, events) = bus::channel(4096).unwrap();
    let pool = Arc::new(PeakPool::new().unwrap());
    (pipewire_worker::init(tx, Arc::clone(&pool)), events, pool)
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "no {what} in {PATIENCE:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Read events until one answers.
fn wait_for<T>(
    events: &Receiver<Event>,
    what: &str,
    mut pick: impl FnMut(Event) -> Option<T>,
) -> T {
    let mut found = None;
    wait_until(what, || {
        events.drain(|event| {
            if found.is_none() {
                found = pick(event);
            }
        });
        found.is_some()
    });
    found.unwrap()
}

fn sink_added(event: Event) -> Option<Stream> {
    match event {
        Event::StreamAdded(s) if s.node_name.as_deref() == Some(SINK) => Some(s),
        _ => None,
    }
}

/// A login can bring the worker up before the session manager, with other apps
/// arriving together with it. They still have to be connected to the sink.
#[test]
#[ignore = "needs pipewire and wireplumber; run with make test-pipewire"]
fn apps_are_heard_when_the_session_manager_starts_last() {
    Session::run(
        "apps_are_heard_when_the_session_manager_starts_last",
        |session| {
            let _pipewire = session.pipewire();
            let (worker, events, pool) = worker();
            let sink = wait_for(&events, "sink", sink_added);

            let _manager = Running::start(&mut Process::new("wireplumber"));
            let _players = [(); 3].map(|()| session.player());

            wait_until("sound on the sink", || {
                let mut heard = false;
                pool.drain(|node, _| heard |= node == sink.id);
                heard
            });
            worker.send(Command::Shutdown);
        },
    );
}

/// The worker with the state it feeds, as the window has them.
struct Mixer {
    app: App,
    worker: Handle,
    events: Receiver<Event>,
    pool: Arc<PeakPool>,
    /// What the events led to being sent, in order.
    commands: Vec<String>,
}

impl Mixer {
    fn new() -> Mixer {
        let (worker, events, pool) = worker();
        Mixer {
            app: state::empty(),
            worker,
            events,
            pool,
            commands: Vec::new(),
        }
    }

    /// Something the user does.
    fn act(&mut self, message: Message) {
        let mut commands = Vec::new();
        state::update(&mut self.app, message, &mut commands);
        for command in commands {
            self.worker.send(command);
        }
    }

    /// Follow the worker until `done`.
    fn follow(&mut self, what: &str, done: impl Fn(&Mixer) -> bool) {
        wait_until(what, || {
            let mut events = Vec::new();
            self.events.drain(|event| events.push(event));
            for event in events {
                let mut commands = Vec::new();
                let message = Message::Worker(Box::new(event));
                state::update(&mut self.app, message, &mut commands);
                for command in commands {
                    self.commands.push(format!("{command:?}"));
                    self.worker.send(command);
                }
            }
            done(self)
        });
    }

    fn sink(&self) -> Option<&Stream> {
        self.app
            .streams
            .values()
            .find(|s| s.node_name.as_deref() == Some(SINK))
    }

    /// The app streams that play, by id.
    fn playing(&self) -> Vec<&Stream> {
        self.app
            .streams
            .values()
            .filter(|s| s.kind == StreamKind::Application)
            .filter(|s| !self.app.tombstoned.contains(&s.id))
            .collect()
    }

    fn hears(&self, node_id: u32) -> bool {
        let mut heard = false;
        self.pool.drain(|node, _| heard |= node == node_id);
        heard
    }
}

/// The worker can be up before PipeWire is, and outlives it. After a restart
/// the new daemon's streams are there, the meters run, commands arrive, and
/// nobody's settings were touched.
#[test]
#[ignore = "needs pipewire and wireplumber; run with make test-pipewire"]
fn the_worker_follows_pipewire_across_a_restart() {
    Session::run("the_worker_follows_pipewire_across_a_restart", |session| {
        let mut mixer = Mixer::new();
        mixer.follow("word that PipeWire is missing", |m| m.app.offline);

        for round in ["first", "second"] {
            let pipewire = session.pipewire();
            // All at once, as the clients of a restarted daemon arrive.
            let manager = Running::start(&mut Process::new("wireplumber"));
            let players = [(); 3].map(|()| session.player());

            mixer.follow(&format!("{round} set of streams"), |m| {
                m.sink().is_some_and(|sink| m.hears(sink.id))
                    && m.playing().len() == 3
                    && m.playing().iter().all(|s| !s.channel_volumes.is_empty())
            });
            assert!(!mixer.app.offline);
            assert!(mixer.app.tombstoned.is_empty(), "every app is back");
            assert!(mixer.commands.is_empty(), "sent {:?}", mixer.commands);

            let sink = mixer.sink().unwrap().id;
            mixer.act(Message::MuteToggled(sink));
            mixer.follow(&format!("mute of the {round} sink"), |m| {
                m.sink().is_some_and(|sink| sink.muted)
            });

            drop((pipewire, manager, players));
            mixer.follow(&format!("end of the {round} daemon"), |m| m.app.offline);
            assert!(mixer.sink().is_none(), "the sink went with its daemon");
            assert!(mixer.playing().is_empty(), "so did the apps' streams");
        }
        mixer.worker.send(Command::Shutdown);
    });
}

/// Whether the session has an app pinned to the sink.
fn pinned() -> bool {
    let listing = Process::new("pw-metadata")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&listing.stdout)
        .lines()
        .any(|line| line.contains("target.object") && line.contains(SINK))
}

/// A pin lives with the session manager, which has to be there to take it. The
/// app it is for can be back first.
#[test]
#[ignore = "needs pipewire and wireplumber; run with make test-pipewire"]
fn a_pin_is_back_after_a_restart() {
    Session::run("a_pin_is_back_after_a_restart", |session| {
        let mut mixer = Mixer::new();
        let pipewire = session.pipewire();
        let manager = Running::start(&mut Process::new("wireplumber"));
        let player = session.player();
        mixer.follow("app and sink", |m| {
            m.sink().is_some_and(|sink| m.hears(sink.id)) && m.playing().len() == 1
        });
        let pin = Message::SetStreamTarget {
            app_id: mixer.playing()[0].id,
            sink_id: mixer.sink().unwrap().id,
        };
        mixer.act(pin);
        mixer.follow("pin", |_| pinned());

        drop((pipewire, manager, player));
        mixer.follow("end of the daemon", |m| m.app.offline);
        let _pipewire = session.pipewire();
        let _player = session.player();
        mixer.follow("app without a session manager", |m| m.playing().len() == 1);
        let _manager = Running::start(&mut Process::new("wireplumber"));
        mixer.follow("pin on the app that came back", |_| pinned());
        mixer.worker.send(Command::Shutdown);
    });
}

/// The next of the worker's connections to a socket the test listens on.
fn accept(socket: &UnixListener) -> UnixStream {
    let mut accepted = None;
    wait_until("connection from the worker", || {
        accepted = socket.accept().ok();
        accepted.is_some()
    });
    accepted.unwrap().0
}

/// A daemon that drops a client while the two are talking resets the
/// connection, which looks different from hanging up on a quiet one. Losing
/// either of the worker's two has to bring it back with new ones.
#[test]
#[ignore = "needs pipewire and wireplumber; run with make test-pipewire"]
fn a_connection_that_is_reset_is_made_again() {
    Session::run("a_connection_that_is_reset_is_made_again", |session| {
        let socket = UnixListener::bind(session.0.join("pipewire-0")).unwrap();
        socket.set_nonblocking(true).unwrap();
        let (worker, _events, _pool) = worker();
        // A message for an object the worker does not have, which it skips.
        let message = [999_u32, 8, 0, 0, 0, 14].map(u32::to_ne_bytes).concat();
        let burst = message.repeat(200);

        for lost in [0, 1, 0, 1] {
            let mut pair = vec![accept(&socket), accept(&socket)];
            let mut reset = pair.remove(lost);
            let talking = Instant::now();
            while talking.elapsed() < Duration::from_millis(100) {
                reset.write_all(&burst).unwrap();
            }
            drop(reset);

            // Sooner than it would give up on a daemon that says nothing.
            let gone = Instant::now();
            let again = accept(&socket);
            assert!(
                gone.elapsed() < Duration::from_secs(3),
                "took {:?}",
                gone.elapsed()
            );
            // Hang up on this pair, so that the next one starts afresh.
            drop((again, accept(&socket), pair));
        }
        worker.send(Command::Shutdown);
    });
}

/// The socket can be there before the daemon answers on it, and after the
/// daemon has died. The window has to say so, not show an empty mixer.
#[test]
#[ignore = "needs pipewire and wireplumber; run with make test-pipewire"]
fn a_daemon_that_does_not_answer_counts_as_missing() {
    Session::run(
        "a_daemon_that_does_not_answer_counts_as_missing",
        |session| {
            let silent = UnixListener::bind(session.0.join("pipewire-0")).unwrap();
            let mut mixer = Mixer::new();
            mixer.follow("word that PipeWire does not answer", |m| m.app.offline);

            // It connects again and again, which is not an answer either.
            for _ in 0..2 {
                drop((accept(&silent), accept(&silent)));
            }
            mixer.follow("nothing", |_| true);
            assert!(mixer.app.offline);

            drop(silent);
            let _pipewire = session.pipewire();
            mixer.follow("sink", |m| m.sink().is_some());
            assert!(!mixer.app.offline);
            mixer.worker.send(Command::Shutdown);
        },
    );
}
