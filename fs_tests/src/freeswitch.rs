//! Managed FreeSWITCH child process, ESL client wrapper, loopback call helper, and event log.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use freeswitch_esl_tokio::{EslClient, EslEventStream, EventFormat};
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tokio::time;

use crate::audio;

/// Which build of `mod_audio_fork.so` the harness loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Rust,
    /// Built with `test-hooks`; runs only the scenarios that need injected panics.
    RustHooks,
}

impl Variant {
    pub fn from_env() -> Self {
        match env::var("AUDIO_FORK_MODULE").as_deref() {
            Ok("rust") | Err(_) => Variant::Rust,
            Ok("rust-hooks") => Variant::RustHooks,
            Ok(other) => panic!("AUDIO_FORK_MODULE must be rust or rust-hooks, not {other}"),
        }
    }

    fn dir_name(self) -> &'static str {
        match self {
            Variant::Rust => "rust",
            Variant::RustHooks => "rust-hooks",
        }
    }
}

/// Running FreeSWITCH instance controlled over ESL for a real-FS test binary.
pub struct FreeSwitch {
    pub variant: Variant,
    pub client: EslClient,
    events: Arc<Events>,
    allowed_crits: Mutex<Vec<String>>,
    /// Storage directory holding generated `.r8`/`.r16` audio files and recordings.
    files: PathBuf,
    child: Child,
    log_file: PathBuf,
    // Kept alive for the lifetime of the process and removed on drop.
    _base: TempDir,
}

impl std::fmt::Debug for FreeSwitch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FreeSwitch")
            .field("variant", &self.variant)
            .finish_non_exhaustive()
    }
}

impl FreeSwitch {
    /// Starts FreeSWITCH, connects over ESL, subscribes to custom events, and loads the variant's
    /// `mod_audio_fork.so`.
    pub async fn start(variant: Variant) -> Self {
        let layout = Layout::from_env();
        let base = TempDir::new();
        let dirs = [
            "log",
            "db",
            "run",
            "temp",
            "mod",
            "conf",
            "storage",
            "recordings",
        ];
        for d in dirs {
            fs::create_dir_all(base.0.join(d)).unwrap();
        }
        fs::copy(
            layout.conf_dir.join("freeswitch.xml"),
            base.0.join("conf/freeswitch.xml"),
        )
        .unwrap();
        let mod_dir = base.0.join("mod");
        for entry in fs::read_dir(&layout.stock_mod_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "so") {
                symlink(&path, &mod_dir.join(path.file_name().unwrap()));
            }
        }
        let module = layout
            .module_dir
            .join(variant.dir_name())
            .join("mod_audio_fork.so");
        assert!(module.exists(), "{} is missing", module.display());
        symlink(&module, &mod_dir.join("mod_audio_fork.so"));

        let log_file = base.0.join("log/freeswitch.log");
        let stdout = fs::File::create(base.0.join("log/stdout.log")).unwrap();
        let mut cmd = Command::new(&layout.freeswitch);
        cmd.args(["-nf", "-nc", "-nonat"]);
        for (flag, dir) in [
            ("-conf", "conf"),
            ("-log", "log"),
            ("-db", "db"),
            ("-run", "run"),
            ("-temp", "temp"),
            ("-mod", "mod"),
            ("-storage", "storage"),
            ("-recordings", "recordings"),
        ] {
            cmd.arg(flag).arg(base.0.join(dir));
        }
        cmd.stdin(Stdio::null())
            .stdout(stdout.try_clone().unwrap())
            .stderr(stdout)
            .kill_on_drop(true);
        let mut child = cmd.spawn().expect("spawning freeswitch");

        let files = base.0.join("storage");
        for rate in [8000, 16000] {
            fs::write(
                files.join(format!("counter.r{}", rate / 1000)),
                counter_file(rate),
            )
            .unwrap();
        }
        let (client, stream) = connect_esl(&mut child).await;
        let subclasses = SUBCLASSES.join(" ");
        client
            .subscribe_events_raw(
                EventFormat::Plain,
                &format!("CHANNEL_EXECUTE_COMPLETE CUSTOM {subclasses}"),
            )
            .await
            .unwrap();
        let events = Arc::new(Events::default());
        tokio::spawn(collect(stream, events.clone()));
        let fs = FreeSwitch {
            variant,
            client,
            events,
            allowed_crits: Mutex::new(Vec::new()),
            files,
            child,
            log_file,
            _base: base,
        };
        fs.api_ok("load mod_audio_fork").await;
        fs
    }

    /// Total user and system CPU time consumed by the FreeSWITCH process so far.
    pub fn cpu_time(&self) -> Duration {
        let pid = self.child.id().expect("freeswitch has exited");
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        // The comm field may contain spaces; fields after the final `)` are space-separated.
        let fields: Vec<&str> = stat[stat.rfind(')').unwrap() + 2..].split(' ').collect();
        let ticks: u64 = fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap();
        // USER_HZ is 100 on Linux targets running the fs-test image.
        Duration::from_millis(ticks * 10)
    }

    /// Number of `mod_audio_fork::buffer_overrun` events observed so far.
    pub fn overruns(&self) -> usize {
        self.events
            .all()
            .iter()
            .filter(|e| e.subclass == "mod_audio_fork::buffer_overrun")
            .count()
    }

    /// Executes an ESL API command and asserts the reply starts with `+OK`.
    pub async fn api_ok(&self, command: &str) {
        let reply = self.api(command).await;
        assert!(reply.starts_with("+OK"), "{command}: {reply}");
    }

    /// Executes an ESL API command and returns its reply body, including `-ERR` and `-USAGE`
    /// replies, panicking only when the ESL connection itself fails.
    pub async fn api(&self, command: &str) -> String {
        let resp = self
            .client
            .api(command)
            .await
            .unwrap_or_else(|e| panic!("api {command}: {e}"));
        resp.body().unwrap_or_default().to_string()
    }

    /// Whitelists an expected CRIT log substring (e.g. an injected panic) during shutdown checks.
    pub fn allow_crit(&self, text: &str) {
        self.allowed_crits.lock().unwrap().push(text.to_string());
    }

    /// Originates a loopback call pair at L16 `rate` with both legs parked.
    pub async fn call(&self, rate: u32) -> Call<'_> {
        let a = self.api("create_uuid").await.trim().to_string();
        // mod_loopback reads this global before originate attaches per-channel variables.
        self.api_ok(&format!("global_setvar loopback_initial_codec=L16@{rate}h"))
            .await;
        self.api_ok(&format!(
            "originate {{origination_uuid={a}}}loopback/answer/default &park"
        ))
        .await;
        let b = self
            .api(&format!("uuid_getvar {a} other_loopback_leg_uuid"))
            .await
            .trim()
            .to_string();
        Call {
            fs: self,
            a,
            b,
            rate,
        }
    }

    /// Waits up to 10 s for a matching event on `session`/`bugname`.
    pub async fn event(&self, session: &str, bugname: &str, subclass: &str) -> FsEvent {
        let wanted =
            |e: &FsEvent| e.session == session && e.bugname == bugname && e.subclass == subclass;
        let wait = async {
            loop {
                let fired = self.events.fired.notified();
                if let Some(e) = self.events.all().into_iter().find(wanted) {
                    return e;
                }
                fired.await;
            }
        };
        time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "no {subclass} for {session}/{bugname}; got {:?}",
                    self.events_of(session)
                )
            })
    }

    /// Returns all collected events for `session` so far.
    pub fn events_all(&self, session: &str) -> Vec<FsEvent> {
        self.events
            .all()
            .into_iter()
            .filter(|e| e.session == session)
            .collect()
    }

    /// Returns all `mod_audio_fork::*` events for `session` so far.
    pub fn events_of(&self, session: &str) -> Vec<FsEvent> {
        self.events
            .all()
            .into_iter()
            .filter(|e| e.session == session && e.subclass.starts_with("mod_audio_fork::"))
            .collect()
    }

    /// Shuts FreeSWITCH down and fails if it exited non-zero or logged an unexpected CRIT line.
    pub async fn stop(mut self) {
        // The ESL connection may close before replying to shutdown.
        let _ = time::timeout(Duration::from_secs(2), self.client.api("fsctl shutdown")).await;
        let status = time::timeout(Duration::from_secs(30), self.child.wait())
            .await
            .expect("freeswitch did not exit within 30 s")
            .unwrap();
        let log = fs::read_to_string(&self.log_file).unwrap_or_default();
        if env::var_os("FS_TESTS_DUMP_LOG").is_some() {
            println!("---- freeswitch.log ----\n{log}---- end of freeswitch.log ----");
        }
        let allowed = self.allowed_crits.lock().unwrap().clone();
        let crits: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("[CRIT]") && !allowed.iter().any(|a| l.contains(a.as_str())))
            .collect();
        assert!(status.success(), "freeswitch exited with {status}");
        assert!(
            crits.is_empty(),
            "freeswitch logged CRIT:\n{}",
            crits.join("\n")
        );
    }
}

/// Active loopback call pair used to feed audio into leg A and record what leg A plays out.
#[derive(Debug)]
pub struct Call<'a> {
    fs: &'a FreeSwitch,
    /// Leg A UUID, where `mod_audio_fork` bugs are attached.
    pub a: String,
    /// Leg B UUID: audio played on leg B enters leg A's read stream.
    pub b: String,
    pub rate: u32,
}

impl Call<'_> {
    /// Runs `uuid_audio_fork <a> <args>` and asserts `+OK`.
    pub async fn fork(&self, args: &str) {
        self.fs
            .api_ok(&format!("uuid_audio_fork {} {args}", self.a))
            .await;
    }

    /// Plays the running 16-bit counter file on leg B so leg A captures it.
    pub async fn play_counter(&self) {
        let file = self.fs.files.join(format!("counter.r{}", self.rate / 1000));
        self.fs
            .api_ok(&format!(
                "uuid_broadcast {} {} aleg",
                self.b,
                file.display()
            ))
            .await;
    }

    /// Feeds digital silence into leg A's write stream so mixed/stereo bugs have write frames.
    pub async fn play_silence_to_a(&self) {
        self.fs
            .api_ok(&format!(
                "uuid_broadcast {} silence_stream://-1,0 aleg",
                self.a
            ))
            .await;
    }

    /// Starts recording what leg B receives from leg A.
    pub async fn record_b(&self) -> PathBuf {
        let file = self
            .fs
            .files
            .join(format!("{}.r{}", self.b, self.rate / 1000));
        self.fs
            .api_ok(&format!("uuid_setvar {} RECORD_READ_ONLY true", self.b))
            .await;
        self.fs
            .api_ok(&format!("uuid_record {} start {}", self.b, file.display()))
            .await;
        file
    }

    /// Like [`Call::record_b`], returning the wall-clock instant when recording started.
    pub async fn record_b_timed(&self) -> (PathBuf, Instant) {
        let file = self.record_b().await;
        (file, Instant::now())
    }

    /// Stops recording on leg B and returns the recorded L16 samples.
    pub async fn recorded_b(&self, file: &Path) -> Vec<i16> {
        self.fs
            .api_ok(&format!("uuid_record {} stop {}", self.b, file.display()))
            .await;
        // FreeSWITCH closes the recording file asynchronously after removing the bug.
        time::sleep(Duration::from_millis(200)).await;
        audio::samples(&fs::read(file).unwrap())
    }

    /// Plays a 60 s sine wave at `hz` on leg B for resampler frequency checks.
    pub async fn play_tone(&self, hz: u32) {
        self.fs
            .api_ok(&format!(
                "uuid_broadcast {} tone_stream://%(60000,0,{hz}) aleg",
                self.b
            ))
            .await;
    }

    /// Returns the media bugs currently attached to leg A from `uuid_buglist`.
    pub async fn bugs(&self) -> String {
        self.fs.api(&format!("uuid_buglist {}", self.a)).await
    }

    pub async fn hangup(self) {
        self.fs.api_ok(&format!("uuid_kill {}", self.a)).await;
    }
}

/// Normalized ESL event captured during a scenario.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEvent {
    /// Custom event subclass, or `Event-Name` for non-custom events.
    pub subclass: String,
    /// Application name on `CHANNEL_EXECUTE_COMPLETE`; `None` for other events.
    pub application: Option<String>,
    pub bugname: String,
    /// Session UUID from `Unique-ID`.
    pub session: String,
    /// `Channel-Name` header populated by `switch_channel_event_set_data`; `None` if omitted.
    pub channel_name: Option<String>,
    /// Event body payload; `None` for bodyless events such as `connect` or `kill_audio`.
    pub body: Option<String>,
}

/// Environment-supplied FreeSWITCH and module artifact paths inside the `fs-test` container.
#[derive(Debug)]
struct Layout {
    freeswitch: PathBuf,
    stock_mod_dir: PathBuf,
    module_dir: PathBuf,
    conf_dir: PathBuf,
}

impl Layout {
    fn from_env() -> Self {
        let var = |name: &str| {
            PathBuf::from(env::var_os(name).unwrap_or_else(|| panic!("{name} must be set")))
        };
        Layout {
            freeswitch: var("FREESWITCH_BIN"),
            stock_mod_dir: var("FREESWITCH_MOD_DIR"),
            module_dir: var("AUDIO_FORK_MODULE_DIR"),
            conf_dir: var("FS_TEST_CONF"),
        }
    }
}

#[derive(Debug, Default)]
struct Events {
    received: Mutex<Vec<FsEvent>>,
    fired: Notify,
}

impl Events {
    fn all(&self) -> Vec<FsEvent> {
        self.received.lock().unwrap().clone()
    }
}

#[derive(Debug)]
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = env::temp_dir().join(format!("fs_tests-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn collect(mut stream: EslEventStream, events: Arc<Events>) {
    while let Some(Ok(event)) = stream.recv().await {
        let header = |name: &str| event.header_str(name).map(str::to_string);
        let Some(subclass) = header("Event-Subclass").or_else(|| header("Event-Name")) else {
            continue;
        };
        events.received.lock().unwrap().push(FsEvent {
            subclass,
            application: header("Application"),
            bugname: header("Audio-Fork-Bugname").unwrap_or_default(),
            session: header("Unique-ID").unwrap_or_default(),
            channel_name: header("Channel-Name"),
            body: event.body().map(str::to_string),
        });
        events.fired.notify_waiters();
    }
}

/// Generates 60 s of a running 16-bit counter starting at 1 as raw little-endian L16.
fn counter_file(rate: u32) -> Vec<u8> {
    (1..=rate * 60)
        .flat_map(|i| (i as u16).to_le_bytes())
        .collect()
}

async fn connect_esl(child: &mut Child) -> (EslClient, EslEventStream) {
    for _ in 0..300 {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("freeswitch exited during startup with {status}");
        }
        if let Ok(conn) = EslClient::connect("127.0.0.1", 8021, "ClueCon").await {
            return conn;
        }
        time::sleep(Duration::from_millis(100)).await;
    }
    panic!("no ESL connection within 30 s");
}

fn symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link)
        .unwrap_or_else(|e| panic!("symlink {}: {e}", link.display()));
}

const SUBCLASSES: [&str; 7] = [
    "mod_audio_fork::connect",
    "mod_audio_fork::connect_failed",
    "mod_audio_fork::disconnect",
    "mod_audio_fork::error",
    "mod_audio_fork::json",
    "mod_audio_fork::kill_audio",
    "mod_audio_fork::buffer_overrun",
];
