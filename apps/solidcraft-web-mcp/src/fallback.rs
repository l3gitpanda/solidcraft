//! The server's own session, for when no browser tab can take a call (docs/web-mcp.md, "With no
//! tab open").
//!
//! The agents' design lives in one place at a time: in the tab being driven, or here, in a
//! headless session like `solidcraft-cli mcp --headless` runs. A call goes to the driven tab when
//! that tab is visible, and runs here otherwise (no tab linked, or the browser has paused a
//! hidden one), so an agent is never left waiting for a person to open a window.
//!
//! The design is carried across as it moves:
//!
//! - **Tab to server.** A tab sends its active design whenever it changes (`{"snapshot"}`), so the
//!   server always holds the tab's latest, the person's own edits included. When a call has to run
//!   here, that copy is opened in the headless session first.
//! - **Server to tab.** When a tab is visible again, or a new one links, and the design changed
//!   here, the tab is sent it (`{"adopt"}`) and opens it as a design of its own. The copy the tab
//!   still holds of it, unchanged since it left, is closed; anything else stays open.
//!
//! Undo history stays where it was made. A tab from an older build of the app sends no
//! snapshots and cannot adopt: with one, the server's session starts from whatever it had.
//!
//! **Designs of their own** (`--session-designs`, docs/web-mcp.md "A design for each session"):
//! the design above, the one the tab shows, is then driven by one MCP session at a time. The first
//! session to make a call while a visible tab is linked and no other session drives it becomes
//! its driver, until that session ends. Every other session works on a headless design of its
//! own, made at its first call, which never moves to a tab. At most [`MAX_OWN_DESIGNS`] are kept;
//! one is discarded when its session ends, or after the session has made no call for the time
//! the server was given.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};
use solidcraft_control::client::outcome;
use solidcraft_engine::Session;
use solidcraft_engine::schema::ParamCheck;
use solidcraft_mcp::{Backend, Headless};
use solidcraft_mcp_server::ProgressReporter;

use crate::backend::TabBackend;
use crate::hub::{Hub, SendError, Waited};

/// The most tabs' snapshots kept. A tab that is gone keeps its snapshot until newer tabs push it
/// out, since the design may have to be carried on from it.
const MAX_SNAPSHOTS: usize = 16;

/// With designs of their own: the most kept at once. A session that would make one more is
/// refused until another ends or is idle long enough to have its design discarded.
pub const MAX_OWN_DESIGNS: usize = 8;

/// The most sessions remembered as having had their design discarded, to tell them once.
const MAX_EXPIRED: usize = 64;

/// A tab's active design, as it last sent it.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// The design's session in the tab (`Session::uid`) and its revision there.
    pub uid: u64,
    pub revision: u64,
    /// Whether it has changes its file does not.
    pub dirty: bool,
    /// Where the tab keeps it (`/data/…` on the server, `/opfs/…` in the browser), if anywhere.
    pub path: Option<String>,
    /// The design file: its JSON, or a design container when it holds binary data (images,
    /// plugin files) JSON cannot carry. `None` when it was too large to send.
    pub bytes: Option<Vec<u8>>,
    at: Instant,
}

/// The design a message carries: its JSON as `text`, or a design container in base64 as `data`.
fn design_bytes(message: &Value) -> Option<Vec<u8>> {
    match (message.get("text").and_then(Value::as_str), message.get("data").and_then(Value::as_str)) {
        (Some(text), _) => Some(text.as_bytes().to_vec()),
        (None, Some(data)) => base64::engine::general_purpose::STANDARD.decode(data).ok(),
        (None, None) => None,
    }
}

/// The design file of `doc`: JSON where it can be, else a design container (binary data).
fn design_file(doc: &solidcraft_engine::doc::Document) -> Result<Vec<u8>, String> {
    solidcraft_engine::io::write_design(doc).or_else(|_| solidcraft_engine::io::write_design_container(doc)).map_err(|e| e.to_string())
}

/// The fields that carry design file `bytes` in a message: `text` for JSON, `data` for a container.
fn carry_fields(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) if !solidcraft_engine::io::is_design_container(bytes) => json!({"text": text}),
        _ => json!({"data": base64::engine::general_purpose::STANDARD.encode(bytes)}),
    }
}

impl Snapshot {
    /// Read a tab's `{"snapshot": …}` message.
    pub fn from_message(message: &Value) -> Option<Snapshot> {
        let uid = message.get("uid")?.as_u64()?;
        let revision = message.get("revision")?.as_u64()?;
        Some(Snapshot {
            uid,
            revision,
            dirty: message.get("dirty").and_then(Value::as_bool).unwrap_or(false),
            path: message.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_string),
            bytes: design_bytes(message),
            at: Instant::now(),
        })
    }
}

/// Where the agents' design is now.
#[derive(Clone, Debug, PartialEq)]
enum Owner {
    /// Nowhere yet: no call has run.
    Nobody,
    /// In tab `0`.
    Tab(u64),
    /// In the server's session, at `revision` when it came here from tab `from` (whose copy was
    /// its session `left`, at that revision), kept by that tab at `origin`.
    Server { revision: u64, from: Option<u64>, left: Option<(u64, u64)>, origin: Option<String> },
}

struct Kept {
    headless: Option<Headless>,
    owner: Owner,
}

/// A headless design of one session's own.
struct OwnDesign {
    headless: Arc<Mutex<Headless>>,
    /// When the session last made a call.
    used: Instant,
}

/// The designs of their own, when sessions have them.
struct Own {
    /// How long a session may make no call before its design is discarded.
    idle: Duration,
    designs: Mutex<HashMap<u64, OwnDesign>>,
    /// Sessions whose design was discarded for idleness, not yet told.
    expired: Mutex<HashSet<u64>>,
    /// The session that drives the tab's design, if one does.
    driver: Mutex<Option<u64>>,
}

/// Which design a session's call works on.
enum Route {
    /// The design the tab shows (every session's, unless sessions have their own).
    Tab,
    /// The session's own.
    Own(Arc<Mutex<Headless>>),
}

/// The server's session and where the agents' design is: one for the whole server, shared by
/// every MCP session as the tab is, unless sessions have designs of their own.
pub struct Fallback {
    hub: Arc<Hub>,
    /// The agent's folders as they were given: a design kept under one of them is on this disk.
    folders: Vec<PathBuf>,
    /// How long a tab has to open a design it is sent.
    wait: Duration,
    step: Duration,
    kept: Mutex<Kept>,
    /// Apart from `kept`, which a long call here holds: a tab's link thread stores its
    /// snapshots without waiting for that call.
    snapshots: Mutex<HashMap<u64, Snapshot>>,
    /// With designs of their own: those designs and the tab's driver.
    own: Option<Own>,
    /// The key the next session's backend is given.
    next_key: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Fallback {
    pub fn new(hub: Arc<Hub>, folders: Vec<PathBuf>, wait: Duration, step: Duration) -> Self {
        Fallback {
            hub,
            folders,
            wait,
            step,
            kept: Mutex::new(Kept { headless: None, owner: Owner::Nobody }),
            snapshots: Mutex::new(HashMap::new()),
            own: None,
            next_key: AtomicU64::new(1),
        }
    }

    /// Give each MCP session a design of its own, discarded after `idle` without a call.
    pub fn with_session_designs(mut self, idle: Duration) -> Self {
        self.own = Some(Own { idle, designs: Mutex::new(HashMap::new()), expired: Mutex::new(HashSet::new()), driver: Mutex::new(None) });
        self
    }

    /// A key for a new session's backend.
    fn new_key(&self) -> u64 {
        self.next_key.fetch_add(1, Ordering::Relaxed)
    }

    /// Whether a visible tab is linked.
    fn tab_visible(&self) -> bool {
        self.hub.active().is_some_and(|tab| !self.hub.hidden(tab))
    }

    /// Discard the designs of sessions idle too long, except one a call is using now.
    fn discard_idle(own: &Own, designs: &mut HashMap<u64, OwnDesign>) {
        let stale: Vec<u64> =
            designs.iter().filter(|(_, d)| d.used.elapsed() >= own.idle && Arc::strong_count(&d.headless) == 1).map(|(key, _)| *key).collect();
        if stale.is_empty() {
            return;
        }
        let mut expired = lock(&own.expired);
        for key in stale {
            designs.remove(&key);
            if expired.len() >= MAX_EXPIRED
                && let Some(any) = expired.iter().next().copied()
            {
                expired.remove(&any);
            }
            expired.insert(key);
        }
    }

    /// Which design session `key`'s call works on now, claiming the tab or making the session's
    /// own design when it has none yet. `Err`: the call is refused, and why.
    fn route(&self, key: u64) -> Result<Route, String> {
        let Some(own) = &self.own else { return Ok(Route::Tab) };
        let mut driver = lock(&own.driver);
        if *driver == Some(key) {
            return Ok(Route::Tab);
        }
        let mut designs = lock(&own.designs);
        Self::discard_idle(own, &mut designs);
        if let Some(design) = designs.get_mut(&key) {
            design.used = Instant::now();
            return Ok(Route::Own(design.headless.clone()));
        }
        if lock(&own.expired).remove(&key) {
            return Err(format!(
                "this session's design was discarded after {} min without a call, unsaved changes included; the next call starts a new, empty design",
                own.idle.as_secs() / 60
            ));
        }
        // A session with no design yet takes the tab when a person has one open and no other
        // session drives it.
        if driver.is_none() && self.tab_visible() {
            *driver = Some(key);
            return Ok(Route::Tab);
        }
        drop(driver);
        if designs.len() >= MAX_OWN_DESIGNS {
            return Err(format!(
                "the server already holds {MAX_OWN_DESIGNS} designs, one for each of the other sessions: try again once one of them ends \
                 or has made no call for {} min",
                own.idle.as_secs() / 60
            ));
        }
        let headless = Arc::new(Mutex::new(Headless::default()));
        designs.insert(key, OwnDesign { headless: headless.clone(), used: Instant::now() });
        Ok(Route::Own(headless))
    }

    /// Session `key`'s own design, without making one or claiming the tab: `Some` when its calls
    /// run on a design of its own (holding it, if it has one yet).
    fn peek_own(&self, key: u64) -> Option<Option<Arc<Mutex<Headless>>>> {
        let own = self.own.as_ref()?;
        let driver = *lock(&own.driver);
        if driver == Some(key) {
            return None;
        }
        let design = lock(&own.designs).get(&key).map(|d| d.headless.clone());
        // With none yet, it would take the tab if one is free and visible.
        if design.is_none() && driver.is_none() && self.tab_visible() {
            return None;
        }
        Some(design)
    }

    /// Session `key` ended: its design, if one of its own, is discarded, and the tab is free.
    fn end(&self, key: u64) {
        let Some(own) = &self.own else { return };
        lock(&own.designs).remove(&key);
        lock(&own.expired).remove(&key);
        let mut driver = lock(&own.driver);
        if *driver == Some(key) {
            *driver = None;
        }
    }

    /// Tab `tab` sent its active design.
    pub fn keep_snapshot(&self, tab: u64, snapshot: Snapshot) {
        let mut snapshots = lock(&self.snapshots);
        snapshots.insert(tab, snapshot);
        while snapshots.len() > MAX_SNAPSHOTS {
            let linked = self.hub.linked();
            let Some(oldest) = snapshots.iter().filter(|(t, _)| !linked.contains(t)).min_by_key(|(_, s)| s.at).map(|(t, _)| *t) else { break };
            snapshots.remove(&oldest);
        }
    }

    fn snapshot(&self, tab: u64) -> Option<Snapshot> {
        lock(&self.snapshots).get(&tab).cloned()
    }

    /// Whether the design's place `path` is one of the agent's folders on this disk.
    fn on_this_disk(&self, path: &str) -> bool {
        let path = std::path::Path::new(path);
        path.is_absolute() && self.folders.iter().any(|f| path.starts_with(f))
    }

    /// Whether a call made now would run here: no visible tab is linked.
    pub fn runs_here(&self) -> bool {
        self.hub.active().is_none_or(|tab| self.hub.hidden(tab))
    }

    /// Make the server's session hold the agents' design before a call runs in it, and give it.
    fn here<'a>(&self, kept: &'a mut Kept) -> Result<&'a mut Headless, String> {
        let from = match kept.owner {
            Owner::Tab(tab) => Some(tab),
            // No call has run yet: the design is the one the driven tab shows, if it sent it.
            Owner::Nobody => self.hub.active(),
            Owner::Server { .. } => return Ok(kept.headless.get_or_insert_with(Headless::default)),
        };
        let snapshot = from.and_then(|tab| self.snapshot(tab));
        let headless = kept.headless.get_or_insert_with(Headless::default);
        let (left, origin) = match (from, snapshot) {
            (Some(tab), Some(snapshot)) => {
                let Some(bytes) = &snapshot.bytes else {
                    return Err(format!(
                        "the design in the browser tab is too large to carry to the server's own session, and no browser tab is visible: \
                         bring that tab to the front (tab {tab})"
                    ));
                };
                let doc = solidcraft_engine::io::read_design(bytes).map_err(|e| format!("the browser tab's design could not be read here: {e}"))?;
                let path = snapshot.path.as_deref().filter(|p| self.on_this_disk(p));
                let mut session = Session::opened_at(doc, None, path);
                session.param_check = headless.session.param_check;
                if snapshot.dirty {
                    session.mark_unsaved();
                }
                *headless = Headless::new(session);
                (Some((snapshot.uid, snapshot.revision)), snapshot.path.clone())
            }
            // A tab that sent nothing (an older build of the app): the session goes on from what
            // it had.
            _ => (None, None),
        };
        let revision = headless.session.design_revision();
        kept.owner = Owner::Server { revision, from: from.filter(|_| left.is_some()), left, origin };
        Ok(kept.headless.get_or_insert_with(Headless::default))
    }

    /// Make tab `tab` hold the agents' design before a call goes to it: when the design is
    /// elsewhere and changed there, the tab is sent it.
    fn to_tab(&self, kept: &mut Kept, tab: u64) -> Result<(), String> {
        let carried = match &kept.owner {
            Owner::Tab(t) if *t == tab => return Ok(()),
            Owner::Nobody => None,
            // Another tab had it (a second window, or this one is a reload): its latest copy.
            Owner::Tab(other) => self.snapshot(*other).and_then(|s| Some(Carried { bytes: s.bytes?, path: s.path, dirty: s.dirty, replace: None })),
            Owner::Server { revision, from, left, origin } => {
                let (revision, from, left, origin) = (*revision, *from, *left, origin.clone());
                let headless = kept.headless.as_mut().ok_or("the server's session is gone")?;
                if headless.session.design_revision() == revision && from == Some(tab) {
                    // Back to the tab it came from, unchanged here: the tab has it as it was.
                    None
                } else {
                    let design = headless.session.design();
                    let bytes = design_file(&design)?;
                    let path = headless.session.path.clone().or(origin);
                    // The tab's own copy, unchanged since it came here, gives way to this one.
                    let replace = if from == Some(tab) { left } else { None };
                    Some(Carried { bytes, path, dirty: headless.session.is_dirty(), replace })
                }
            }
        };
        if let Some(carried) = carried
            && self.hub.carries(tab)
        {
            self.adopt(tab, carried)?;
        }
        kept.owner = Owner::Tab(tab);
        Ok(())
    }

    /// Send tab `tab` a design to open, and wait until it has.
    fn adopt(&self, tab: u64, carried: Carried) -> Result<(), String> {
        let mut adopt = carry_fields(&carried.bytes);
        adopt["path"] = json!(carried.path);
        adopt["dirty"] = json!(carried.dirty);
        adopt["replace"] = json!(carried.replace.map(|(uid, revision)| json!({"uid": uid, "revision": revision})));
        let message = json!({"adopt": adopt});
        let what = "opening the agents' design";
        let failed = |why: String| format!("the agents' design could not be moved into the browser tab: {why}");
        let ticket = self.hub.send(tab, message, what).map_err(|e| match e {
            SendError::NoTab => failed("the tab closed or reloaded".into()),
            SendError::Write(e) => failed(format!("the tab's link broke ({e})")),
        })?;
        match self.hub.wait(ticket, self.wait, self.step, |_| true) {
            Waited::Reply(reply) => outcome(&reply).map_err(failed)?,
            Waited::Running => {
                self.hub.forget(ticket.id);
                return Err(failed(format!("the tab did not open it within {} s", self.wait.as_secs())));
            }
            Waited::Lost => return Err(failed("the tab closed or reloaded".into())),
        };
        // The app starts on its Home page, which covers the design: the first time the agents
        // reach a tab, it is closed (as `TabBackend` does for a call).
        if self.hub.first_call(tab)
            && let Ok(ticket) = self.hub.send(tab, json!({"method": "ui.home", "params": {"open": false}}), "leaving the Home page")
        {
            self.hub.forget(ticket.id);
        }
        Ok(())
    }

    /// A tab linked or was shown: when the agents' design is in the server's session and that tab
    /// is the one driven, it is carried there now, so a person opening the app sees it at once.
    pub fn offer(&self, tab: u64) {
        let mut kept = lock(&self.kept);
        if !matches!(kept.owner, Owner::Server { .. }) || self.hub.active() != Some(tab) || self.hub.hidden(tab) || !self.hub.carries(tab) {
            return;
        }
        if let Err(e) = self.to_tab(&mut kept, tab) {
            solidcraft_engine::note!("solidcraft-web-mcp: {e}");
        }
    }

    /// Where the design is, for `/mcp-link/status`.
    pub fn status(&self) -> Value {
        // A call running here holds the lock: then the design is here.
        match self.kept.try_lock().map(|k| k.owner.clone()) {
            Ok(Owner::Tab(_)) => json!("tab"),
            Ok(Owner::Nobody) => json!(null),
            Ok(Owner::Server { .. }) | Err(_) => json!("server"),
        }
    }

    /// With designs of their own: how many sessions have one, and whether a session drives the
    /// tab's, for `/mcp-link/status`.
    pub fn own_status(&self) -> Option<Value> {
        let own = self.own.as_ref()?;
        let mut designs = lock(&own.designs);
        Self::discard_idle(own, &mut designs);
        Some(json!({"designs": designs.len(), "limit": MAX_OWN_DESIGNS, "tab_driven": lock(&own.driver).is_some()}))
    }
}

/// A design on its way to a tab.
struct Carried {
    bytes: Vec<u8>,
    path: Option<String>,
    dirty: bool,
    /// The tab's own copy to close once this one is open: its session and revision.
    replace: Option<(u64, u64)>,
}

/// The backend of one MCP session: the driven tab when it is visible, the server's session when
/// not.
pub struct Switch {
    tab: TabBackend,
    fallback: Arc<Fallback>,
    url: String,
    /// This session, to the fallback (its own design, and whether it drives the tab).
    key: u64,
}

impl Switch {
    pub fn new(tab: TabBackend, fallback: Arc<Fallback>, url: impl Into<String>) -> Self {
        let key = fallback.new_key();
        Switch { tab, fallback, url: url.into(), key }
    }

    /// Whether this session's next call runs in the server: no request of its own is still
    /// running in a tab, and no visible tab is linked (or the session works on a design of its
    /// own).
    fn here(&self) -> bool {
        !self.tab.waiting() && (self.fallback.runs_here() || self.fallback.peek_own(self.key).is_some())
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        self.fallback.end(self.key);
    }
}

impl Backend for Switch {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        // What the tab's backend answers itself: nothing is ever left running here.
        if method.starts_with("control.") {
            return self.tab.call(method, params);
        }
        if self.tab.waiting() {
            return self.tab.call(method, params);
        }
        if let Route::Own(headless) = self.fallback.route(self.key)? {
            return lock(&headless).call(method, params);
        }
        let mut kept = lock(&self.fallback.kept);
        match self.fallback.hub.active().filter(|tab| !self.fallback.hub.hidden(*tab)) {
            Some(tab) => {
                self.fallback.to_tab(&mut kept, tab)?;
                drop(kept);
                self.tab.call_on(tab, method, params)
            }
            None => self.fallback.here(&mut kept)?.call(method, params),
        }
    }

    fn supports_plugin_tools(&mut self) -> bool {
        if let Some(own) = self.fallback.peek_own(self.key) {
            return own.map_or_else(|| Headless::default().supports_plugin_tools(), |h| lock(&h).supports_plugin_tools());
        }
        self.here() && lock(&self.fallback.kept).headless.get_or_insert_with(Headless::default).supports_plugin_tools()
    }

    fn has_ui(&self) -> bool {
        !self.here()
    }

    fn describe(&self) -> String {
        format!(
            "the SolidCraft web app in the browser tab linked at {url} while one is visible; with none, a headless session in the server, \
             whose design moves to the tab when one is opened at {url}",
            url = self.url
        )
    }

    fn design_path(&self) -> Option<String> {
        if let Some(own) = self.fallback.peek_own(self.key) {
            return own.and_then(|h| lock(&h).design_path());
        }
        if !self.here() {
            return None;
        }
        lock(&self.fallback.kept).headless.as_ref().and_then(Backend::design_path)
    }

    fn in_process(&self) -> bool {
        self.here()
    }

    fn notice(&self) -> Option<String> {
        if self.fallback.peek_own(self.key).is_some() {
            return Some(
                "This ran in this session's own design in the server (no window; images are drawn by the server). Each MCP session has \
                 its own here; the browser tab shows another session's, or none. Save the design to keep it: it is discarded when this \
                 session ends or stays idle."
                    .to_string(),
            );
        }
        if self.here() {
            Some(format!(
                "No browser tab is visible, so this ran in the server's own session (no window; images are drawn by the server). The design \
                 moves to the browser tab when one is opened or brought to the front at {}.",
                self.url
            ))
        } else {
            self.tab.notice()
        }
    }

    fn param_check(&self) -> ParamCheck {
        if let Some(own) = self.fallback.peek_own(self.key) {
            return own.map_or(ParamCheck::Off, |h| lock(&h).param_check());
        }
        if self.here() {
            return lock(&self.fallback.kept).headless.as_ref().map_or(ParamCheck::Off, Backend::param_check);
        }
        ParamCheck::Off
    }

    fn set_progress(&mut self, progress: Option<ProgressReporter>) {
        self.tab.set_progress(progress);
    }

    fn design_state(&mut self) -> Option<solidcraft_mcp::DesignState> {
        if let Some(own) = self.fallback.peek_own(self.key) {
            return own.and_then(|h| lock(&h).design_state());
        }
        if !self.here() {
            return None;
        }
        lock(&self.fallback.kept).headless.as_mut().and_then(Backend::design_state)
    }
}
