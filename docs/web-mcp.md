# MCP for the web app

`solidcraft-web-mcp` (in `apps/solidcraft-web-mcp`) serves the web app and lets an MCP client
drive the design open in a browser tab. An agent calls the same tools as with
`solidcraft-cli mcp` ([mcp.md](mcp.md)); each call runs in the tab's own engine and is drawn by
that computer's GPU, so a person watches the model being built, live, in their browser. With no
tab open, the server runs the calls itself and hands the design to the next tab that opens
([With no tab open](#with-no-tab-open)).

This is an addition of this fork; upstream SolidCraft has no MCP link for the web app.

## How it fits together

```
MCP client ──HTTP──▶ solidcraft-web-mcp ──WebSocket──▶ browser tab (the web app)
(Claude Code)        /mcp                /mcp-link      runs each request, draws the result
                     serves the app's files too
```

One server, one port:

| Path | What it is |
|---|---|
| `/` | The web app's files (what `trunk build --release` makes) |
| `/mcp` | MCP over HTTP (the Streamable HTTP transport), for agents |
| `/mcp-link` | The WebSocket each open tab holds to the server |
| `/mcp-link/status` | How many tabs are linked, as JSON (no token needed) |
| `/healthz` | `ok` while the server runs |

The web app is built with the `mcp-link` feature (off by default). With it, a tab connects to
`mcp-link` beside the page it was loaded from and hands each request it receives to the same
queue `window.solidcraft` feeds ([browser-api.md](browser-api.md)). The tools themselves are
`solidcraft-mcp`'s, unchanged: the server gives them the tab as their backend where
`solidcraft-cli mcp` gives them the desktop app.

## Run it with Docker

From the repository root:

```sh
export SOLIDCRAFT_WEB_MCP_TOKEN="$(openssl rand -hex 32)"
docker compose -f packaging/docker/compose.mcp.yaml up -d
```

That pulls `ghcr.io/l3gitpanda/solidcraft-web-mcp:latest`, which the fork's GitHub Actions
build from its `main` (see [The image](#the-image)), so the server needs no build tools or
spare memory. To build the image yourself instead, set `SOLIDCRAFT_IMAGE=solidcraft-web-mcp:local`
and `SOLIDCRAFT_PULL_POLICY=build` (in the environment or a `.env` file beside the compose
file). The build compiles the web app and the server, which takes a while (an hour or more on
four cores) and a lot of memory: packaging the web app (Trunk's `wasm-bindgen` step) needs about
20 GB of RAM and swap together, and is killed part-way with less. Then:

1. Open `http://localhost:8080/#mcp-token=<the token>` once. The tab keeps the token in the
   browser's storage and takes it out of the address; later visits to `http://localhost:8080/`
   link on their own.
2. Add the server to your MCP client. For Claude Code:

   ```sh
   claude mcp add --transport http solidcraft http://localhost:8080/mcp \
     --header "Authorization: Bearer $SOLIDCRAFT_WEB_MCP_TOKEN"
   ```

3. Ask the agent to model something, and watch the tab.

`curl http://localhost:8080/mcp-link/status` says whether a tab is linked.

### Behind a reverse proxy

Browsers give a page WebGPU and private file storage only over HTTPS (or on `localhost`), so on
a server put a TLS reverse proxy in front. It must:

- pass WebSocket upgrades for `/mcp-link`;
- not buffer `/mcp` (a tool call's reply is an event stream; the server sends
  `X-Accel-Buffering: no` and a keep-alive line every 15 seconds);
- allow a request to take several minutes (a long rebuild).

Set `SOLIDCRAFT_WEB_MCP_URL` to the public address (`https://cad.example/`): the tools' messages
name it when they ask for a tab to be opened. If the proxy does not pass the browser's `Host`
header through, also name the public origin in `SOLIDCRAFT_WEB_MCP_ORIGINS`
(`https://cad.example`), or the server refuses the tab as a page from another site.

## Run it without Docker

```sh
cd apps/solidcraft-web && trunk build --release --features mcp-link && cd ../..
cargo run --release -p solidcraft-web-mcp -- --data ~/solidcraft-data
```

It listens on `127.0.0.1:8080` and needs no token there. `solidcraft-web-mcp --help` lists the
options; each has an environment variable:

| Option | Variable | Meaning |
|---|---|---|
| `--listen ADDR:PORT` | `SOLIDCRAFT_WEB_MCP_LISTEN` | Where to listen (default `127.0.0.1:8080`) |
| `--site DIR` | `SOLIDCRAFT_WEB_MCP_SITE` | The built web app (default `dist/web`) |
| `--data DIR` | `SOLIDCRAFT_WEB_MCP_DATA` | A folder agents may read and write in; the flag may repeat |
| `--url URL` | `SOLIDCRAFT_WEB_MCP_URL` | Where people open the app, for messages |
| `--allow-origin ORIGIN` | `SOLIDCRAFT_WEB_MCP_ORIGINS` (comma-separated) | Origins allowed besides the server's own |
| `--open-link` | `SOLIDCRAFT_WEB_MCP_OPEN_LINK=1` | Tabs link without the token |
| `--tab-only` | `SOLIDCRAFT_WEB_MCP_TAB_ONLY=1` | With no visible tab, calls fail instead of running in the server |
| `--session-designs` | `SOLIDCRAFT_WEB_MCP_SESSION_DESIGNS=1` | Each MCP session works on a design of its own ([below](#a-design-for-each-session)); cannot go with `--tab-only` |
| | `SOLIDCRAFT_WEB_MCP_TOKEN` | The token; required when listening beyond this computer |

## Who may connect

- **Agents** send the token as `Authorization: Bearer <token>` on every request to `/mcp`.
  Listening on anything but this computer's own address without a token is refused at start.
- **Tabs** send the token in their first message. A tab without it is refused, and says so in
  the browser's console. `--open-link` drops this check, for a proxy that signs people in
  itself: then anyone who can load the page can have their tab driven and can see the agents'
  files as they pass through.
- A request that names another site in `Origin` is refused, so a page elsewhere cannot use a
  visitor's browser to reach the server. Without a token the server also answers only under
  this computer's own names.

The token is all that stands between the network and the agents' files and your open design:
keep the server on a network you trust, or behind a proxy with its own sign-in.

## Files

A browser tab has no disk. The tools assume one (a screenshot is written, then read; `open` and
`export` name paths), so the server copies files around each call:

- before a call, every file the call names that exists in the data folder is sent to the tab;
- after it, what the tab wrote under the data folder comes back to disk.

So an agent uses absolute paths under the data folder (`/data` in the image), as in
`export {path: "/data/bracket.step"}` or `execute {command: "file.save_as", params: {path:
"/data/bracket.sc"}}`, and the files are there afterwards for anything else that mounts the
volume. Paths outside the data folder are refused, as `solidcraft-cli mcp --allow-dir` refuses
them. The tab's own storage (`/opfs/…`, a design opened from the computer) is untouched: a
person can still open and save designs in the browser as usual.

Files are copied whole, in 4 MiB pieces, up to 512 MiB each. A file on disk is replaced only once
its copy has arrived complete, so a save cut short leaves the earlier file as it was.

### Recent designs

The app's Home page lists the designs this browser holds. The agents' designs are on the
server's disk instead, so the server tells each tab about them as it links: the designs under
the data folder (`.sc` and older design files, newest first, at most 50, four folders deep at
most, hidden ones left out) join the end of **Recent designs**, each showing when it last
changed. A design already listed keeps its place, one removed from the list (×) stays removed,
and one gone from the disk leaves the list the next time the tab links.

- **Opening** one asks the server for its file, then opens it as any design.
- **Saving** a design that lives in the data folder (one opened from Home, or one an agent
  opened or saved) writes it to the server's disk at once, not only after the next agent call.
  A save made while the tab is not linked fails and says so: the design is then only in the
  tab, unsaved.

The tab remembers the server's folders between visits, so those entries stay listed while it
links again.

## With no tab open

Agents do not need a browser. While no tab is linked, or the browser has paused the one that is
(a background tab, a minimised window), each call runs in a headless session inside the server,
the same engine `solidcraft-cli mcp --headless` runs, and every tool result says so. Its images
are drawn by the server's CPU, and the server does the modelling work.

The design follows the agents between the tab and the server:

- **Tab to server.** A tab sends the server its design (the one shown) every time it changes,
  your own edits included. When a call has to run in the server, it starts from that copy, kept
  where the tab kept it.
- **Server to tab.** When a tab is shown again, or one is opened, and the design changed in the
  server meanwhile, the tab opens it at once as a design of its own, and the Home page closes.
  The tab's own copy, if it is still the design shown and unchanged since it left, is closed in
  its favour; anything else stays open. If nothing changed in the server, the tab keeps its own
  copy, undo history and all.

Undo history stays where it was made: work done in the server arrives in the tab as one
opened design. A design too large to send (over 48 MiB as a file) cannot move to the server:
calls then fail and ask for its tab to be brought to the front. A tab of an older build of the
app (a cached page) sends nothing and opens nothing; reload it to pick up the new one.

`curl http://localhost:8080/mcp-link/status` shows where the design is (`"design"`: `"tab"` or
`"server"`). `--tab-only` turns all of this off: then a call with no visible tab fails and names
the address to open, as before.

### A design for each session

By default every MCP session works on the same design: the one above, which the tab shows. Two
agents working at once then change each other's model, and one's undo takes back the other's
steps. With `--session-designs` (or `SOLIDCRAFT_WEB_MCP_SESSION_DESIGNS=1`), each session gets a
design of its own instead:

- **One session drives the tab.** The first session to make a tool call while a tab is shown, and
  no other session drives it, becomes the tab's driver until that session ends. Its design is the
  one above: it moves between the tab and the server as described there.
- **An idle driver gives the tab up** after an hour without a call, so a client that crashed does
  not keep it. If no other session has taken the tab by the driver's next call, it simply carries
  on there. If one has, that call is refused once and says so, and the call after it starts a
  new, empty design of the session's own.
- **Every other session works headless, on its own design.** It is made empty at the session's
  first tool call, runs in the server like any call with no tab, and never moves to a tab. Tool
  results say so. A session that already has a design of its own keeps it, even when the tab
  becomes free: the next new session takes the tab. Listing the tools, looking up commands or
  reading the bundled skills makes no design and does not take the tab.
- **At most 8 are kept.** A session whose first call would make a ninth is refused, with the
  reason, until another ends or goes idle. Calls run one at a time within a session; different
  sessions' calls can run at the same time, each on its own design, beside the driver's.
- **They are discarded** when their session ends, when the session has made no call for an hour
  (counted from the end of its last call, never during one), or when the server stops. Unsaved
  work goes with them: save to a file under `--data` to keep it.
- **An idle discard is told once.** The session's next tool call that needs the design is refused
  and says what happened; nothing of it runs. The call after it starts a new, empty design of the
  session's own, never the one in the tab.
- **Sessions with work are the last to go.** The server keeps 32 sessions. When one more opens, a
  session with no design, which does not drive the tab, is closed first (the one unused longest);
  one with a design goes only when there is no other.

`/mcp-link/status` then also shows `"session_designs"`: how many designs are kept, the limit,
and whether a session drives the tab.

## What to expect

- **The tab need not stay open, but watch it visible.** A browser pauses a hidden tab, so while
  yours is hidden the calls run in the server instead ([above](#with-no-tab-open)); show it again
  to see the result.
- **The first call leaves the Home page.** The app starts on Home, which covers the design; the
  first call to reach a tab closes it, so you see what is being built. After that Home is yours
  to open and close.
- **One tab is driven:** the one that linked last. Opening the app in a second window moves the
  agents, and their design, to it; closing it moves them back. A call already running stays with
  the tab it began in, files and all.
- **A reload ends the session in the tab.** A request running then is lost, and the tool says
  so. The reloaded tab is sent the agents' design afresh on the next call, beside whatever the
  browser restores.
- **Long requests.** A call still running after four minutes returns `still running:`; the
  `pending` tool waits for its result, as with the desktop app. A request cannot be cancelled
  once the tab has it: the page has one thread.
- **Several agents** may connect at once (each MCP session has its own server state), but they
  share the one design in the tab, one request at a time. With `--session-designs` only one
  session drives the tab, and each of the others has a design of its own
  ([above](#a-design-for-each-session)).

## Keeping up with upstream

The addition is contained so that merging upstream stays easy:

- new: `apps/solidcraft-web-mcp/` (the server, with its own session in `src/fallback.rs`),
  `apps/solidcraft-web/src/mcp_link.rs` (the tab's side), `packaging/docker/Dockerfile.mcp` and its `.dockerignore`, `packaging/docker/compose.mcp.yaml`,
  `.github/workflows/fork-upstream-sync.yml` and `scripts/fork/` (the nightly sync, below),
  `.github/workflows/fork-image.yml` and `packaging/docker/smoke-test-mcp.sh` (the image), this
  page;
- touched: `apps/solidcraft-web/src/main.rs` (a `mod` line, two calls, the Home page's
  hooks for the server's designs and a small helper, all behind the feature),
  `apps/solidcraft-web/src/files.rs` (one arm: a save into the server's folders goes to the
  server), `apps/solidcraft-web/Cargo.toml` (the feature), `xtask/src/layers.rs` (the new
  crate's row), `crates/ui-egui/src/control.rs` (one line: `ui.render` writes its picture
  through `vfs`, so a tab can keep it), `Cargo.lock` (the new crate; no new third-party crates).

The server uses `solidcraft-mcp`'s public API (`Server`, `Backend`), so a change to those
upstream shows up as a compile error in `apps/solidcraft-web-mcp/src/backend.rs` or `mcp.rs`.
`cargo test -p solidcraft-web-mcp` runs the server against a stand-in tab.

### The nightly sync

`.github/workflows/fork-upstream-sync.yml` keeps the fork's `main` following upstream's without
anyone pressing "Sync fork". Each night (09:23 UTC, or at once from the Actions tab: *Fork
upstream sync*, *Run workflow*) it:

1. turns off upstream's own workflows in the fork and cancels their waiting runs
   (`scripts/fork/quiet-upstream-workflows.sh`). They ask for upstream's paid runners, which the
   fork does not have, so they only ever sat queued. The fork's own workflows (`fork-*.yml`)
   stay on, as does any file named in the repository variable `SYNC_KEEP_WORKFLOWS`;
2. merges upstream's `main` into the fork's (`scripts/fork/merge-upstream.sh`). A clash in
   `Cargo.lock` alone is settled by taking upstream's lockfile and letting cargo add this
   page's crate back, so upstream's versions are kept;
3. checks the addition still holds: `cargo clippy -p solidcraft-web-mcp --all-targets -- -D
   warnings`, `cargo test -p solidcraft-web-mcp`, and `cargo check -p solidcraft-web --target
   wasm32-unknown-unknown --features mcp-link`;
4. pushes the merge to `main` (never forced).

When the merge clashes or a check fails, `main` is left alone and the run opens a pull request
from the `upstream-sync` branch, then fails, so GitHub emails about it. Resolve or fix it on
that branch and merge; until that pull request is merged or closed, later runs wait for it.

It needs one secret, because GitHub's built-in token may not push upstream's changes to
`.github/workflows/`. Create a fine-grained personal access token (GitHub, Settings, Developer
settings, Fine-grained tokens) for this repository only, with **Contents**, **Workflows**,
**Pull requests** and **Actions** set to *Read and write*, and save it as the repository secret
`SYNC_TOKEN` (the repository's Settings, Secrets and variables, Actions). Without it the run
stops at once and says so. When the token expires, the run fails the same way: make a new one.

Its push to `main` starts the image build below, so a clean sync ends with a new image.

### The image

`.github/workflows/fork-image.yml` builds `packaging/docker/Dockerfile.mcp` from the fork's
`main` on every push to it (each nightly sync, and any merge), runs
`packaging/docker/smoke-test-mcp.sh` against it (the app is served with its MCP link compiled
in, MCP answers `initialize` with the token and refuses without it), and publishes it as
`ghcr.io/l3gitpanda/solidcraft-web-mcp`, tagged `latest` and `sha-<commit>`. GitHub's runner
has 16 GB of memory, so the job adds 24 GB of swap for the `wasm-bindgen` step; each run's
summary gives the peak it reached. A pull request that changes the recipe gets the same build
and test, unpublished. Pin a `sha-` tag in `SOLIDCRAFT_IMAGE` to stay on one build.

The package is private when first published. Either make it public (the package's page on
GitHub, Package settings, Change visibility), or log the host in once with a token that may
read packages: `docker login ghcr.io -u l3gitpanda`.

To move the server to a newer image: `docker compose -f packaging/docker/compose.mcp.yaml pull`
and `up -d`. To have that happen on its own, run Watchtower (or one of its maintained forks;
the original is no longer maintained) on the host: the compose file labels the service
`com.centurylinklabs.watchtower.enable=true`, so a Watchtower started with `--label-enable`
updates this container and nothing else.
