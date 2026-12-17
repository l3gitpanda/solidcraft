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
//! session to make a tool call while a visible tab is linked and no other session drives it
//! becomes its driver, until that session ends or makes no call for the idle time the server was
//! given. Every other session works on a headless design of its own, made at its first tool call,
//! which never moves to a tab. At most [`MAX_OWN_DESIGNS`] are kept; one is discarded when its
//! session ends, or after the session has made no call for the idle time. `Place` has the states
//! a session goes through. Only a tool call that works on a design makes one or claims the tab:
//! listing tools, reading resources and describing commands do neither.

use std::cell::{Cell, RefCell};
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
type OwnDesign = Arc<Mutex<Headless>>;

/// What an idle session lost.
#[derive(Clone, Copy)]
enum Loss {
    /// Its own design, discarded.
    Design,
    /// The tab, which another session has driven since.
    Tab,
}

/// Where a session works, when sessions have designs of their own.
enum Place {
    /// Nowhere yet. Its first tool call that works on a design takes the tab when one is visible
    /// and free, and makes a design of its own otherwise.
    Unplaced,
    /// On the design the tab shows. At most one session does.
    Drives,
    /// It drove the tab and went idle, so another session may take it. None has: its next call
    /// drives it again.
    Released,
    /// On its own design.
    Own(OwnDesign),
    /// It went idle and lost what it worked on. Every call that needs a design is refused until a
    /// whole tool call has been refused, and so has told the agent ([`Fallback::told`]): a refusal
    /// outside a tool call (`tools/list`), or one a tool passes over on its way to the command,
    /// changes nothing.
    Lost(Loss),
    /// It was told so. Its next call makes a new design of its own, and never takes the tab: the
    /// refusal promised an empty design, not the one a person has open.
    Told,
}

/// One MCP session, when sessions have designs of their own.
struct Member {
    place: Place,
    /// When a call of the session last ended.
    used: Instant,
    /// How many calls are in progress (a tool call, and the backend calls in it): the session is
    /// not idle while there is one.
    busy: usize,
}

/// The sessions, when they have designs of their own.
struct Own {
    /// How long a session may make no call before it loses its design, or the tab.
    idle: Duration,
    /// Everything about who works where, under one lock. Nothing is waited for while it is held:
    /// no design, no tab.
    members: Mutex<HashMap<u64, Member>>,
}

impl Own {
    /// Take from the sessions idle for `idle` their design or the tab. The discarded designs go
    /// to `gone`, for the caller to drop once it has let go of the lock.
    fn sweep(members: &mut HashMap<u64, Member>, idle: Duration, gone: &mut Vec<OwnDesign>) {
        for member in members.values_mut().filter(|m| m.busy == 0 && m.used.elapsed() >= idle) {
            member.place = match std::mem::replace(&mut member.place, Place::Unplaced) {
                Place::Own(design) => {
                    gone.push(design);
                    Place::Lost(Loss::Design)
                }
                Place::Drives => Place::Released,
                other => other,
            };
        }
    }

    /// Why a session that lost what it worked on is refused. `batch` reads "refused this call
    /// without running it" as nothing having run.
    fn refusal(&self, loss: Loss) -> String {
        let min = self.idle.as_secs() / 60;
        match loss {
            Loss::Design => format!(
                "this session's design was discarded after {min} min without a call, unsaved changes included, so the server refused this \
                 call without running it; the next call starts a new, empty design"
            ),
            Loss::Tab => format!(
                "this session made no call for {min} min, and another session has driven the browser tab's design since, so the server \
                 refused this call without running it; the next call starts a new, empty design of this session's own"
            ),
        }
    }
}

/// How many of the sessions have a design of their own.
fn own_designs(members: &HashMap<u64, Member>) -> usize {
    members.values().filter(|m| matches!(m.place, Place::Own(_))).count()
}

/// Whether a session drives the tab.
fn tab_driven(members: &HashMap<u64, Member>) -> bool {
    members.values().any(|m| matches!(m.place, Place::Drives))
}

/// Which design a session's call works on.
enum Route {
    /// The design the tab shows (every session's, unless sessions have their own).
    Tab,
    /// The session's own.
    Own(OwnDesign),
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
    /// The key the next session is given.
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
        self.own = Some(Own { idle, members: Mutex::new(HashMap::new()) });
        self
    }

    /// Whether a visible tab is linked.
    fn tab_visible(&self) -> bool {
        self.hub.active().is_some_and(|tab| !self.hub.hidden(tab))
    }

    /// Take from the sessions idle too long their design, or the tab. The server does this now
    /// and then; `route` and `own_status` do too, so neither counts a design past its time.
    pub fn discard_idle(&self) {
        if let Some(own) = &self.own {
            self.discard_idle_for(own.idle);
        }
    }

    /// [`Fallback::discard_idle`], for sessions idle for `idle` (zero: every one with no call in
    /// progress, for a test that cannot wait).
    pub(crate) fn discard_idle_for(&self, idle: Duration) {
        let Some(own) = &self.own else { return };
        let mut gone = Vec::new();
        Own::sweep(&mut lock(&own.members), idle, &mut gone);
    }

    /// Which design session `key`'s call works on now, claiming the tab or making the session's
    /// own design when it has none yet. `Err`: the call is refused, and why.
    fn route(&self, key: u64) -> Result<Route, String> {
        let Some(own) = &self.own else { return Ok(Route::Tab) };
        let visible = self.tab_visible();
        // Declared before the lock, so dropped after it is let go.
        let mut gone = Vec::new();
        let mut members = lock(&own.members);
        Own::sweep(&mut members, own.idle, &mut gone);
        let (driven, designs) = (tab_driven(&members), own_designs(&members));
        let Some(member) = members.get_mut(&key) else { return Err("this MCP session has ended".into()) };
        let claims = match &member.place {
            Place::Drives => return Ok(Route::Tab),
            Place::Own(design) => return Ok(Route::Own(design.clone())),
            Place::Lost(loss) => return Err(own.refusal(*loss)),
            // Nobody has driven it since: its design is as this session left it.
            Place::Released => true,
            // A session with no design yet takes the tab when a person has one open and no other
            // session drives it.
            Place::Unplaced => visible && !driven,
            Place::Told => false,
        };
        if claims {
            member.place = Place::Drives;
            for other in members.values_mut().filter(|m| matches!(m.place, Place::Released)) {
                other.place = Place::Lost(Loss::Tab);
            }
            return Ok(Route::Tab);
        }
        if designs >= MAX_OWN_DESIGNS {
            return Err(format!(
                "the server already holds {MAX_OWN_DESIGNS} designs, one for each of the other sessions, so it refused this call without \
                 running it: try again once one of them ends or has made no call for {} min",
                own.idle.as_secs() / 60
            ));
        }
        let design = Arc::new(Mutex::new(Headless::default()));
        member.place = Place::Own(design.clone());
        Ok(Route::Own(design))
    }

    /// Session `key`'s own design, without making one or claiming the tab: `Some` when its calls
    /// run on a design of its own (holding it, if it has one yet).
    fn peek_own(&self, key: u64) -> Option<Option<OwnDesign>> {
        let own = self.own.as_ref()?;
        let visible = self.tab_visible();
        let members = lock(&own.members);
        match members.get(&key).map(|m| &m.place) {
            Some(Place::Drives | Place::Released) => None,
            Some(Place::Own(design)) => Some(Some(design.clone())),
            // With none yet, it would take the tab if one is free and visible.
            Some(Place::Unplaced) if visible && !tab_driven(&members) => None,
            _ => Some(None),
        }
    }

    /// Why session `key` is refused, when it lost what it worked on and has not been told.
    fn lost(&self, key: u64) -> Option<String> {
        let own = self.own.as_ref()?;
        match lock(&own.members).get(&key)?.place {
            Place::Lost(loss) => Some(own.refusal(loss)),
            _ => None,
        }
    }

    /// A tool call of session `key` was refused because it lost what it worked on: the agent
    /// knows now, and its next call starts anew.
    fn told(&self, key: u64) {
        let Some(own) = &self.own else { return };
        if let Some(member) = lock(&own.members).get_mut(&key)
            && matches!(member.place, Place::Lost(_))
        {
            member.place = Place::Told;
        }
    }

    /// A session opened: its key.
    fn begin(&self) -> u64 {
        let key = self.next_key.fetch_add(1, Ordering::Relaxed);
        if let Some(own) = &self.own {
            lock(&own.members).insert(key, Member { place: Place::Unplaced, used: Instant::now(), busy: 0 });
        }
        key
    }

    /// Session `key` ended: its design, if one of its own, is discarded, and the tab is free.
    fn end(&self, key: u64) {
        let Some(own) = &self.own else { return };
        // Two steps: the design is dropped after the lock is let go.
        let gone = lock(&own.members).remove(&key);
        drop(gone);
    }

    /// The sessions that have a design of their own, drive the tab or have a call in progress:
    /// the last to give way when there are too many sessions. None when all share one design.
    pub fn holding(&self) -> HashSet<u64> {
        let Some(own) = &self.own else { return HashSet::new() };
        let holds = |m: &Member| m.busy > 0 || matches!(m.place, Place::Drives | Place::Own(_));
        lock(&own.members).iter().filter(|(_, m)| holds(m)).map(|(key, _)| *key).collect()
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
        self.discard_idle();
        let members = lock(&own.members);
        Some(json!({"designs": own_designs(&members), "limit": MAX_OWN_DESIGNS, "tab_driven": tab_driven(&members)}))
    }
}

/// One MCP session's place with the fallback, from when the session opens until it ends.
pub struct Seat {
    fallback: Arc<Fallback>,
    key: u64,
}

impl Seat {
    pub fn new(fallback: Arc<Fallback>) -> Self {
        let key = fallback.begin();
        Seat { fallback, key }
    }

    /// What [`Fallback::holding`] names this session by.
    pub fn key(&self) -> u64 {
        self.key
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.fallback.end(self.key);
    }
}

/// A call of a session in progress: the session is not idle while one lives, and its idle time
/// starts anew when it ends.
struct Using {
    fallback: Arc<Fallback>,
    key: u64,
}

impl Using {
    fn new(seat: &Seat) -> Self {
        let using = Using { fallback: seat.fallback.clone(), key: seat.key };
        using.change(|member| member.busy = member.busy.saturating_add(1));
        using
    }

    fn change(&self, change: impl FnOnce(&mut Member)) {
        if let Some(own) = &self.fallback.own
            && let Some(member) = lock(&own.members).get_mut(&self.key)
        {
            change(member);
        }
    }
}

impl Drop for Using {
    fn drop(&mut self) {
        self.change(|member| {
            member.busy = member.busy.saturating_sub(1);
            member.used = Instant::now();
        });
    }
}

/// Whether a request only lists or describes what there is, whatever design is open: it makes no
/// design and claims no tab.
fn only_describes(method: &str, params: &Value) -> bool {
    match method {
        "engine.commands" | "ui.help" => true,
        "engine.execute" | "command" => {
            matches!(params.get("command").and_then(Value::as_str), Some("plugin.tools" | "engine.commands" | "engine.describe"))
        }
        _ => false,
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
    /// This session, to the fallback (its own design, and whether it drives the tab).
    seat: Seat,
    url: String,
    /// With designs of their own: the tool call in progress. `solidcraft_mcp::Server` calls
    /// `set_progress` just before each tool call and again just after it, and asks for `notice`
    /// after that; what it calls outside the two (`tools/list`, resources, the selection it adds
    /// to a reply) is no tool call. With no progress token both calls carry `None`, so they are
    /// told apart by turns.
    in_call: RefCell<Option<Using>>,
    /// Whether the last tool call ran in the session's own design.
    ran_own: Cell<bool>,
    /// Whether the last tool call was refused because the session had lost what it worked on.
    refused: Cell<bool>,
}

impl Switch {
    pub fn new(tab: TabBackend, seat: Seat, url: impl Into<String>) -> Self {
        Switch { tab, seat, url: url.into(), in_call: RefCell::new(None), ran_own: Cell::new(false), refused: Cell::new(false) }
    }

    /// [`Fallback::peek_own`] for this session.
    fn peek_own(&self) -> Option<Option<OwnDesign>> {
        self.seat.fallback.peek_own(self.seat.key)
    }

    /// Whether this session's next call runs in the server: it works on a design of its own, or
    /// no request of its own is still running in a tab and no visible tab is linked.
    fn here(&self) -> bool {
        self.peek_own().is_some() || (!self.tab.waiting() && self.seat.fallback.runs_here())
    }

    /// The tool call in progress, if any, ended. One refused for what the session lost has told
    /// the agent so.
    fn end_call(&self) {
        let ended = self.in_call.take();
        if ended.is_some() && self.refused.get() {
            self.seat.fallback.told(self.seat.key);
        }
    }

    /// Run a call on the design the tab shows: in the tab when it is visible, here when not.
    fn call_shared(&mut self, method: &str, params: Value) -> Result<Value, String> {
        if self.tab.waiting() {
            return self.tab.call(method, params);
        }
        let fallback = &self.seat.fallback;
        let mut kept = lock(&fallback.kept);
        match fallback.hub.active().filter(|tab| !fallback.hub.hidden(*tab)) {
            Some(tab) => {
                fallback.to_tab(&mut kept, tab)?;
                drop(kept);
                self.tab.call_on(tab, method, params)
            }
            None => fallback.here(&mut kept)?.call(method, params),
        }
    }

    /// Answer a call that must neither make a design nor claim the tab, from what the session
    /// works on, or from an empty session when that is nothing yet.
    fn look(&mut self, method: &str, params: Value) -> Result<Value, String> {
        match self.peek_own() {
            None => self.call_shared(method, params),
            Some(Some(design)) => lock(&design).call(method, params),
            Some(None) => match self.seat.fallback.lost(self.seat.key) {
                // Not the tool call's refusal, which is still to come: a reader of a resource is
                // not shown an empty design in place of the lost one.
                Some(why) if !only_describes(method, &params) => Err(why),
                _ => Headless::default().call(method, params),
            },
        }
    }
}

impl Backend for Switch {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        // What the tab's backend answers itself: nothing is ever left running here.
        if method.starts_with("control.") {
            return self.tab.call(method, params);
        }
        if self.seat.fallback.own.is_none() {
            return self.call_shared(method, params);
        }
        let _using = Using::new(&self.seat);
        if self.in_call.borrow().is_none() || only_describes(method, &params) {
            return self.look(method, params);
        }
        match self.seat.fallback.route(self.seat.key) {
            Ok(Route::Tab) => self.call_shared(method, params),
            Ok(Route::Own(design)) => {
                self.ran_own.set(true);
                lock(&design).call(method, params)
            }
            Err(why) => {
                if self.seat.fallback.lost(self.seat.key).is_some() {
                    self.refused.set(true);
                }
                Err(why)
            }
        }
    }

    fn supports_plugin_tools(&mut self) -> bool {
        if let Some(own) = self.peek_own() {
            return own.map_or_else(|| Headless::default().supports_plugin_tools(), |h| lock(&h).supports_plugin_tools());
        }
        self.here() && lock(&self.seat.fallback.kept).headless.get_or_insert_with(Headless::default).supports_plugin_tools()
    }

    fn has_ui(&self) -> bool {
        !self.here()
    }

    fn describe(&self) -> String {
        if self.seat.fallback.own.is_some() {
            return format!(
                "the SolidCraft web app in the browser tab linked at {url}, which one MCP session at a time drives: this one, if that tab is \
                 visible and free at its first call; otherwise a headless session in the server with a design of this session's own, which \
                 never moves to the tab and is discarded when the session ends or stays idle (save it to keep it)",
                url = self.url
            );
        }
        format!(
            "the SolidCraft web app in the browser tab linked at {url} while one is visible; with none, a headless session in the server, \
             whose design moves to the tab when one is opened at {url}",
            url = self.url
        )
    }

    fn design_path(&self) -> Option<String> {
        if let Some(own) = self.peek_own() {
            return own.and_then(|h| lock(&h).design_path());
        }
        if !self.here() {
            return None;
        }
        lock(&self.seat.fallback.kept).headless.as_ref().and_then(Backend::design_path)
    }

    fn in_process(&self) -> bool {
        self.here()
    }

    fn notice(&self) -> Option<String> {
        // Over by now; said here too, so that a tool call can never be taken as still going on.
        self.end_call();
        if self.refused.get() {
            // Said beside the tool's own error, which may be about something else (a mistake in
            // the arguments found after the refusal).
            return Some(
                "Nothing of this call ran: this session stayed idle and lost the design it worked on. The next call starts a new, empty one."
                    .to_string(),
            );
        }
        if self.ran_own.get() {
            return Some(
                "This ran in this session's own design in the server (no window; images are drawn by the server). Each MCP session has \
                 its own here; the browser tab shows another session's, or none. Save the design to keep it: it is discarded when this \
                 session ends or stays idle."
                    .to_string(),
            );
        }
        if self.peek_own().is_some() {
            return None;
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
        if let Some(own) = self.peek_own() {
            return own.map_or(ParamCheck::Off, |h| lock(&h).param_check());
        }
        if self.here() {
            return lock(&self.seat.fallback.kept).headless.as_ref().map_or(ParamCheck::Off, Backend::param_check);
        }
        ParamCheck::Off
    }

    fn set_progress(&mut self, progress: Option<ProgressReporter>) {
        if self.seat.fallback.own.is_some() {
            // By turns: a tool call starts, then ends (`in_call`). A reporter is only given at a start.
            let starts = progress.is_some() || self.in_call.borrow().is_none();
            self.end_call();
            if starts {
                self.ran_own.set(false);
                self.refused.set(false);
                *self.in_call.borrow_mut() = Some(Using::new(&self.seat));
            }
        }
        self.tab.set_progress(progress);
    }

    fn design_state(&mut self) -> Option<solidcraft_mcp::DesignState> {
        if let Some(own) = self.peek_own() {
            return own.and_then(|h| lock(&h).design_state());
        }
        if !self.here() {
            return None;
        }
        lock(&self.seat.fallback.kept).headless.as_mut().and_then(Backend::design_state)
    }
}
