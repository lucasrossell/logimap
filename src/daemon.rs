use crate::{
    commands,
    config::Config,
    icons,
    inject::{self, STOP},
    paint, render,
};
use anyhow::{Result, ensure};
use logilinux::{Button, Event, Keypad};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use zbus::blocking::{Connection, Proxy};
const KWIN: &str = "org.kde.KWin";
const SCRIPT: &str = "logimap-focus";
const BUS: &str = "org.logimap.Focus1";
const RETRY: Duration = Duration::from_secs(2);
pub fn install(bus: &Connection) -> Result<()> {
    const SOURCE: &str = include_str!("../kwin_script/logimap-focus.js");
    let scripting = Proxy::new(bus, KWIN, "/Scripting", "org.kde.kwin.Scripting")?;
    let folder = crate::config::path()?
        .parent()
        .ok_or_else(|| anyhow::anyhow!("config directory"))?
        .to_owned();
    let path = folder.join("logimap-focus.js");
    if scripting.call::<_, _, bool>("isScriptLoaded", &(SCRIPT,))? {
        // Replace a script loaded by an older logimap, which KWin otherwise
        // keeps running until the session ends.
        if fs::read_to_string(&path).is_ok_and(|s| s == SOURCE) {
            return Ok(());
        }
        scripting.call::<_, _, bool>("unloadScript", &(SCRIPT,))?;
        diagnostic!("Replacing the KWin script");
    }
    fs::create_dir_all(&folder)?;
    let tmp = tempfile::NamedTempFile::new_in(folder)?;
    fs::write(tmp.path(), SOURCE)?;
    tmp.persist(&path)?;
    let id: i32 = scripting.call("loadScript", &(path.to_string_lossy().as_ref(), SCRIPT))?;
    ensure!(id >= 0, "KWin refused script");
    Proxy::new(
        bus,
        KWIN,
        format!("/Scripting/Script{id}"),
        "org.kde.kwin.Script",
    )?
    .call::<_, _, ()>("run", &())?;
    Ok(())
}
/// What a key press does.
#[derive(Debug, PartialEq)]
enum Action {
    Keys(Vec<inject::Step>),
    /// A `run:` command and the focused window's caption.
    Run(String, Option<String>),
    /// Press a `toggle:` chord and leave it down.
    Hold(Vec<u16>),
    /// Let go of held `toggle:` chords.
    Release(Vec<Vec<u16>>),
}
/// Work for the input thread.
enum Input {
    Steps(Vec<inject::Step>),
    Hold(Vec<u16>),
    Release(Vec<Vec<u16>>),
}
enum Message {
    /// Window class, caption and process id.
    Focus(String, String, i32),
    Press(Button),
}
struct Focus(SyncSender<Message>);
#[zbus::interface(name = "org.logimap.Focus1")]
impl Focus {
    async fn notify(
        &self,
        class: &str,
        _resource: &str,
        title: &str,
        pid: i32,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] bus: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let owner = zbus::fdo::DBusProxy::new(bus)
            .await?
            .get_name_owner(
                zbus::names::BusName::try_from(KWIN)
                    .map_err(|_| zbus::fdo::Error::Failed("invalid bus name".into()))?,
            )
            .await?;
        if header.sender() != Some(&*owner) || class.len() > 4096 || title.len() > 65536 {
            return Err(zbus::fdo::Error::AccessDenied(
                "invalid focus notification".into(),
            ));
        }
        self.0
            .try_send(Message::Focus(class.into(), title.into(), pid))
            .map_err(|_| zbus::fdo::Error::Failed("busy".into()))
    }
}
/// Config, profile, page, and the held `toggle:` keys as a GRID_i bit mask.
type Job = (Arc<Config>, String, usize, u16);
type Pending = Arc<Mutex<Option<Job>>>;
fn display(tx: SyncSender<Message>, next: Pending, wake: mpsc::Receiver<()>) {
    let mut current = None;
    let mut cache = HashMap::new();
    while !STOP.load(Ordering::Relaxed) {
        let result = (|| -> Result<()> {
            let mut device = Keypad::open()?;
            let mut reader = device.reader()?;
            diagnostic!("Keypad opened");
            let disconnected = AtomicBool::new(false);
            thread::scope(|scope| {
                scope.spawn(|| {
                    while !STOP.load(Ordering::Relaxed) && !disconnected.load(Ordering::Relaxed) {
                        match reader.ready(Duration::from_millis(200)) {
                            Ok(false) => continue,
                            Err(_) => break,
                            Ok(true) => {}
                        }
                        let Ok(events) = reader.read() else { break };
                        for event in events {
                            if let Event::Button(button, true) = event {
                                let _ = tx.try_send(Message::Press(button));
                            }
                        }
                    }
                    disconnected.store(true, Ordering::Relaxed);
                });
                let mut dirty = true;
                while !STOP.load(Ordering::Relaxed) && !disconnected.load(Ordering::Relaxed) {
                    if let Some(job) = next.lock().ok().and_then(|mut p| p.take()) {
                        if current
                            .as_ref()
                            .is_none_or(|old: &Job| !Arc::ptr_eq(&old.0, &job.0))
                        {
                            cache.clear();
                            // Pick up newly installed apps and icon themes.
                            icons::clear_caches();
                        }
                        current = Some(job);
                        dirty = true;
                    }
                    if dirty && let Some((cfg, name, page, held)) = &current {
                        let key = (name.clone(), *page, *held);
                        if cache.len() >= 32 {
                            cache.clear();
                        }
                        let result = (|| -> Result<()> {
                            if !cache.contains_key(&key) {
                                cache.insert(
                                    key.clone(),
                                    render::tiles_held(&cfg.profiles[name], *page, *held)?,
                                );
                            }
                            paint(&mut device, &cache[&key])
                        })();
                        if let Err(e) = result {
                            disconnected.store(true, Ordering::Relaxed);
                            return Err(e);
                        }
                        dirty = false;
                    }
                    let _ = wake.recv_timeout(Duration::from_millis(200));
                }
                Ok(())
            })
        })();
        if let Err(e) = result {
            diagnostic!("Keypad unavailable: {e}");
        }
        if !STOP.load(Ordering::Relaxed) {
            let _ = wake.recv_timeout(RETRY);
        }
    }
}
struct State {
    cfg: Arc<Config>,
    name: String,
    pages: HashMap<String, usize>,
    focus: Option<(String, String, i32)>,
    /// Chords held down by `toggle:` keys.
    held: Vec<Vec<u16>>,
    dirty: bool,
}
impl State {
    fn new(cfg: Config) -> Self {
        Self {
            name: cfg.default_profile.clone(),
            cfg: Arc::new(cfg),
            pages: HashMap::new(),
            focus: None,
            held: vec![],
            dirty: true,
        }
    }
    /// Apply a new config; returns the held chords to release, since the
    /// binding that would let go of one may be gone.
    fn reload(&mut self, new: Config) -> Vec<Vec<u16>> {
        self.pages.retain(|key, i| {
            if let Some(p) = new.profiles.get(key) {
                *i = (*i).min(p.count() - 1);
                true
            } else {
                false
            }
        });
        self.name = self
            .focus
            .as_ref()
            .map_or(&*new.default_profile, |(c, t, _)| new.resolve(c, t))
            .to_owned();
        self.cfg = Arc::new(new);
        self.dirty = true;
        std::mem::take(&mut self.held)
    }
    fn page(&self) -> usize {
        self.pages.get(&self.name).copied().unwrap_or(0)
    }
    fn toggle_chord(&self, i: usize) -> Option<Vec<u16>> {
        let b = self.cfg.profiles[&self.name]
            .page(self.page())
            .get(&format!("GRID_{i}"))?;
        inject::chord(commands::toggle(&b.shortcut)?).ok()
    }
    fn paint_job(&mut self) -> Option<Job> {
        let held = (0..9)
            .filter(|&i| self.toggle_chord(i).is_some_and(|c| self.held.contains(&c)))
            .fold(0, |mask, i| mask | 1 << i);
        std::mem::take(&mut self.dirty)
            .then(|| (self.cfg.clone(), self.name.clone(), self.page(), held))
    }
    fn handle(&mut self, msg: Message) -> Option<Action> {
        let profile = &self.cfg.profiles[&self.name];
        match msg {
            Message::Focus(c, t, pid) => {
                let name = self.cfg.resolve(&c, &t);
                if self.name != name {
                    self.name = name.to_owned();
                    self.dirty = true;
                }
                // Caption changes re-send focus for the same window; only a
                // real switch lets go of held keys, so W doesn't keep typing
                // into whatever you switched to.
                let switched = self
                    .focus
                    .as_ref()
                    .is_none_or(|(oc, _, op)| (oc, *op) != (&c, pid));
                self.focus = Some((c, t, pid));
                if switched && !self.held.is_empty() {
                    self.dirty = true;
                    return Some(Action::Release(std::mem::take(&mut self.held)));
                }
            }
            Message::Press(Button::Grid(i)) => {
                if let Some(chord) = self.toggle_chord(i as usize) {
                    self.dirty = true;
                    return Some(match self.held.iter().position(|c| *c == chord) {
                        Some(n) => Action::Release(vec![self.held.remove(n)]),
                        None => {
                            self.held.push(chord.clone());
                            Action::Hold(chord)
                        }
                    });
                }
                let b = profile.page(self.page()).get(&format!("GRID_{i}"))?;
                if let Some(cmd) = commands::command(&b.shortcut) {
                    let caption = self.focus.as_ref().map(|(_, t, _)| t.clone());
                    return Some(Action::Run(cmd.to_owned(), caption));
                }
                return inject::parse(&b.shortcut).ok().map(Action::Keys);
            }
            Message::Press(key @ (Button::Previous | Button::Next)) => {
                let n = profile.count();
                if n > 1 {
                    let next = (self.page() + if key == Button::Next { 1 } else { n - 1 }) % n;
                    self.pages.insert(self.name.clone(), next);
                    self.dirty = true;
                }
            }
            _ => {}
        }
        None
    }
}
pub fn run(config: Config, path: PathBuf) -> Result<()> {
    let bus = Connection::session()?;
    let (tx, rx) = mpsc::sync_channel(128);
    bus.object_server()
        .at("/org/logimap/Focus1", Focus(tx.clone()))?;
    bus.request_name_with_flags(BUS, zbus::fdo::RequestNameFlags::DoNotQueue.into())?;
    diagnostic!("Acquired org.logimap.Focus1");
    if let Err(e) = install(&bus) {
        diagnostic!("KWin integration: {e}");
    }
    use signal_hook::{
        consts::{SIGHUP, SIGINT, SIGTERM},
        iterator::Signals,
    };
    static RELOAD: AtomicBool = AtomicBool::new(false);
    let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP])?;
    let signal_thread = thread::spawn(move || {
        for signal in signals.forever() {
            if signal == SIGHUP {
                RELOAD.store(true, Ordering::Relaxed);
            } else {
                STOP.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
    let (send, receive) = mpsc::sync_channel::<Input>(16);
    let worker = thread::spawn(move || {
        let mut backend = inject::Injector::open().ok();
        if backend.is_some() {
            diagnostic!("Using built-in uinput");
        } else {
            diagnostic!("uinput unavailable, keyboard fallback only");
        }
        let mut held: Vec<Vec<u16>> = vec![];
        while let Ok(input) = receive.recv() {
            if STOP.load(Ordering::Relaxed) {
                break;
            }
            let result = match (input, &mut backend) {
                (Input::Steps(steps), Some(i)) => i.run(&steps),
                (Input::Steps(steps), None) => inject::fallback(&steps),
                (Input::Hold(chord), Some(i)) => {
                    held.push(chord.clone());
                    i.hold(&chord)
                }
                (Input::Hold(_), None) => Err(anyhow::anyhow!("toggle keys require uinput")),
                (Input::Release(chords), backend) => {
                    let mut result = Ok(());
                    for chord in chords {
                        if let Some(n) = held.iter().position(|c| *c == chord) {
                            held.remove(n);
                            if let Some(i) = backend.as_mut() {
                                result = result.and(i.release(&chord));
                            }
                        }
                    }
                    result
                }
            };
            if let Err(e) = result {
                diagnostic!("Input failed: {e}");
                // Destroying the old virtual devices lets go of their keys.
                held.clear();
                backend = inject::Injector::open().ok();
            }
        }
        if let Some(i) = backend.as_mut() {
            for chord in held {
                let _ = i.release(&chord);
            }
        }
    });
    let next = Arc::new(Mutex::new(None));
    let pending = next.clone();
    let (wake, events) = mpsc::sync_channel(1);
    let hardware = thread::spawn(move || display(tx, pending, events));
    let mut state = State::new(config);
    let stamp = || fs::metadata(&path).and_then(|m| m.modified()).ok();
    let mut last = stamp();
    let mut check = Instant::now();
    while !STOP.load(Ordering::Relaxed) {
        if check.elapsed() >= Duration::from_millis(400) {
            check = Instant::now();
            let updated = stamp();
            if RELOAD.swap(false, Ordering::Relaxed) || last != updated {
                last = updated;
                match Config::load(&path) {
                    Ok(new) => {
                        let held = state.reload(new);
                        if !held.is_empty() {
                            let _ = send.send(Input::Release(held));
                        }
                    }
                    Err(e) => diagnostic!("Keeping previous configuration: {e:#}"),
                }
            }
        }
        if let Some(job) = state.paint_job() {
            if let Ok(mut slot) = next.lock() {
                *slot = Some(job);
            }
            let _ = wake.try_send(());
        }
        if let Ok(msg) = rx.recv_timeout(Duration::from_millis(200)) {
            match state.handle(msg) {
                Some(Action::Keys(steps)) => {
                    if send.try_send(Input::Steps(steps)).is_err() {
                        diagnostic!("Macro queue full");
                    }
                }
                // Wait for room rather than drop these: a lost release
                // would leave a key stuck down.
                Some(Action::Hold(chord)) => {
                    let _ = send.send(Input::Hold(chord));
                }
                Some(Action::Release(chords)) => {
                    let _ = send.send(Input::Release(chords));
                }
                Some(Action::Run(cmd, caption)) => {
                    if let Err(e) = commands::run(&cmd, caption.as_deref()) {
                        diagnostic!("Command failed to start: {e}");
                    }
                }
                None => {}
            }
        }
    }
    drop(send);
    let _ = wake.try_send(());
    let _ = worker.join();
    let _ = hardware.join();
    let _ = signal_thread.join();
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_state() -> Result<()> {
        let mut cfg: Config = serde_json::from_str(
            r#"{"profiles":{"default":{"keys":{"GRID_0":{"shortcut":"a"}},"extra_pages":[{},{"GRID_0":{"shortcut":"b"}}]},"zed":{"match":{"wm_class":"zed"}}}}"#,
        )?;
        cfg.validate()?;
        let mut state = State::new(cfg.clone());
        assert_eq!(state.paint_job().map(|j| j.2), Some(0));
        assert_eq!(
            state.handle(Message::Press(Button::Grid(0))),
            Some(Action::Keys(inject::parse("a")?))
        );
        assert_eq!(state.handle(Message::Press(Button::Previous)), None);
        assert_eq!(
            state.handle(Message::Press(Button::Grid(0))),
            Some(Action::Keys(inject::parse("b")?))
        );
        assert_eq!(state.page(), 2);
        let mut cfg2 = cfg.clone();
        cfg2.profiles["default"].extra_pages[1]
            .entry("GRID_1".into())
            .or_default()
            .shortcut = "run: kate {dir}".into();
        state.reload(cfg2);
        state.handle(Message::Focus("app".into(), "/tmp — Dolphin".into(), 1));
        assert_eq!(
            state.handle(Message::Press(Button::Grid(1))),
            Some(Action::Run(
                "kate {dir}".into(),
                Some("/tmp — Dolphin".into())
            ))
        );
        state.reload(cfg.clone());
        state.handle(Message::Focus("ZED".into(), String::new(), 2));
        assert_eq!(
            state.paint_job().map(|(_, n, i, _)| (n, i)),
            Some(("zed".into(), 0))
        );
        state.handle(Message::Press(Button::Next));
        assert!(state.paint_job().is_none());
        state.handle(Message::Focus("other".into(), String::new(), 3));
        assert_eq!(state.page(), 2);
        state.handle(Message::Press(Button::Next));
        assert_eq!(state.page(), 0);
        state.handle(Message::Press(Button::Previous));
        cfg.profiles["default"].extra_pages.pop();
        state.reload(cfg.clone());
        assert_eq!(state.page(), 1);
        assert!(state.paint_job().is_some());
        state.reload(cfg);
        assert!(state.paint_job().is_some());
        Ok(())
    }
    #[test]
    fn toggles() -> Result<()> {
        let mut cfg: Config = serde_json::from_str(
            r#"{"profiles":{"default":{"keys":{"GRID_3":{"shortcut":"toggle:shift+w"},"GRID_4":{"shortcut":"toggle:w"}}}}}"#,
        )?;
        cfg.validate()?;
        let mut state = State::new(cfg.clone());
        let press = |s: &mut State, i| s.handle(Message::Press(Button::Grid(i)));
        let mask = |s: &mut State| s.paint_job().map(|j| j.3);
        assert_eq!(mask(&mut state), Some(0));
        state.handle(Message::Focus("game".into(), "Game".into(), 7));
        assert_eq!(press(&mut state, 4), Some(Action::Hold(vec![17])));
        assert_eq!(press(&mut state, 3), Some(Action::Hold(vec![42, 17])));
        assert_eq!(mask(&mut state), Some(0b11000));
        // A caption change in the same window keeps the keys down.
        assert_eq!(
            state.handle(Message::Focus("game".into(), "Level 2".into(), 7)),
            None
        );
        assert_eq!(press(&mut state, 4), Some(Action::Release(vec![vec![17]])));
        assert_eq!(mask(&mut state), Some(0b01000));
        // Switching windows lets go of everything.
        assert_eq!(
            state.handle(Message::Focus("konsole".into(), String::new(), 8)),
            Some(Action::Release(vec![vec![42, 17]]))
        );
        assert_eq!(mask(&mut state), Some(0));
        // So does reloading the config.
        assert_eq!(press(&mut state, 4), Some(Action::Hold(vec![17])));
        assert_eq!(state.reload(cfg), vec![vec![17]]);
        assert_eq!(mask(&mut state), Some(0));
        Ok(())
    }
    #[test]
    fn focus_owner() -> Result<()> {
        // A private bus prevents tests from interacting with the desktop session.
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        struct Bus(Child);
        impl Drop for Bus {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let runtime = tempfile::tempdir()?;
        let mut bus = Bus(Command::new("dbus-daemon")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()?);
        let stdout = bus
            .0
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
        let mut output = String::new();
        BufReader::new(stdout).read_line(&mut output)?;
        let addr = output.trim();
        ensure!(!addr.is_empty(), "private bus unavailable");
        let connect = || zbus::blocking::connection::Builder::address(addr)?.build();
        let owner = connect()?;
        owner.request_name(KWIN)?;
        let other = connect()?;
        let server = connect()?;
        let (tx, rx) = mpsc::sync_channel(1);
        server
            .object_server()
            .at("/org/logimap/Focus1", Focus(tx))?;
        server.request_name_with_flags(BUS, zbus::fdo::RequestNameFlags::DoNotQueue.into())?;
        assert!(
            other
                .request_name_with_flags(BUS, zbus::fdo::RequestNameFlags::DoNotQueue.into())
                .is_err()
        );
        let send = |conn: &Connection| {
            Proxy::new(conn, BUS, "/org/logimap/Focus1", BUS)?
                .call::<_, _, ()>("Notify", &("app", "resource", "title", 42i32))
        };
        assert!(send(&other).is_err());
        send(&owner)?;
        assert!(matches!(rx.try_recv(),Ok(Message::Focus(c,t,42)) if c=="app"&&t=="title"));
        Ok(())
    }
}
