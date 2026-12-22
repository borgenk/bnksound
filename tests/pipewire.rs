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
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bnksound::bus::{self, Receiver};
use bnksound::domain::Stream;
use bnksound::meter::PeakPool;
use bnksound::pipewire_worker::{self, Command, Event, Handle};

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

/// The worker can be up before PipeWire is, and outlives it. After a restart it
/// has the new daemon's streams, its meters run and its commands arrive.
#[test]
#[ignore = "needs pipewire and wireplumber; run with make test-pipewire"]
fn the_worker_follows_pipewire_across_a_restart() {
    Session::run("the_worker_follows_pipewire_across_a_restart", |session| {
        let (worker, events, pool) = worker();
        wait_for(&events, "word that PipeWire is missing", |event| {
            matches!(event, Event::Disconnected).then_some(())
        });

        let mut lost = Vec::new();
        for round in ["first", "second"] {
            let pipewire = session.pipewire();
            // All at once, as the clients of a restarted daemon arrive.
            let manager = Running::start(&mut Process::new("wireplumber"));
            let players = [(); 3].map(|()| session.player());

            let mut live = Vec::new();
            let sink = wait_for(&events, &format!("{round} sink"), |event| {
                if let Event::StreamAdded(s) = &event {
                    live.push(s.id);
                }
                sink_added(event)
            });
            wait_until(&format!("sound on the {round} sink"), || {
                let mut heard = false;
                pool.drain(|node, _| heard |= node == sink.id);
                heard
            });
            worker.send(Command::SetMute {
                node_id: sink.id,
                mute: true,
            });
            wait_for(&events, &format!("mute of the {round} sink"), |event| {
                match event {
                    Event::StreamAdded(s) => live.push(s.id),
                    Event::StreamUpdated(s) if s.id == sink.id && s.muted => return Some(()),
                    _ => {}
                }
                None
            });

            drop((pipewire, manager, players));
            wait_for(&events, &format!("end of the {round} daemon"), |event| {
                match event {
                    Event::StreamAdded(s) => live.push(s.id),
                    Event::StreamRemoved(id) => live.retain(|known| *known != id),
                    Event::Disconnected => return Some(()),
                    _ => {}
                }
                None
            });
            lost.push(live);
        }
        assert_eq!(lost, [[0_u32; 0]; 2], "streams that outlived their daemon");
        worker.send(Command::Shutdown);
    });
}
