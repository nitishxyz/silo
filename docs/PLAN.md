# Plan: a block multiplexer (server, client, sync)

Status: decisions locked for v1 (section 10). Phases 0 to 8 are built (Phase 8: [`PHASE8.md`](PHASE8.md),
[`LUA.md`](LUA.md), [`LOGIN_SERVER.md`](LOGIN_SERVER.md)). Sources: upstream Ghostty `main` (`d2865b8f`, 2026-10-18), `desktop-platform`
(libghostty-vt terminal + CEF browser, Linux), `torrz`/Ohara (GPUI fork, bundled daemon, iroh 1.3).

---

## 1. Prior art: snapshot-based attach

The reference design is an existing server/client terminal multiplexer:
- A native client rendering with libghostty, and one server binary that is also the CLI.
- Runtime: a unix socket `server.sock` in the app support directory, plus `servers/<id>/runtime.json`
  (`{endpoint, pid, instance_id}`) and `start.lock`.
- Per-terminal **encrypted snapshot files** (`terminal/<server-pid>/<uuid>.snap`), most likely libghostty
  snapshots kept for recovery or restart.

### Snapshot handoff: done by upstream libghostty, nothing custom

That server links these exported symbols: `ghostty_snapshot_encode*`, `ghostty_snapshot_decoder_{new,ready,next,decode}`,
`ghostty_terminal_continuation_*`, `ghostty_terminal_vt_write_until_ground`, and `ghostty_terminal_compress`. They
are all **public upstream API** (`include/ghostty/vt/snapshot.h`, `src/terminal/snapshot/`).

The snapshot format, which is also the attach flow:

```
GHOSTSNP v1 | TERMINAL | SCREEN+PAGEs (active area) | CONTINUATION | READY | HISTORY+PAGEs (newest->oldest) | FINISH
```

- Every record is CRC32C-protected.
- **TERMINAL** carries cols/rows/px, scroll region, current/saved/default modes, mouse event/format/shape,
  modify-other-keys, the password-input flag, cursor defaults, dynamic colors, the palette and its overrides,
  tab stops, pwd, title and scrollback limits.
- **SCREEN** carries the cursor, saved cursor, charsets G0–G3, protected mode, the **kitty keyboard flag stack**
  and hyperlinks. Primary and alternate screens are both included.
- **CONTINUATION** carries the unfinished VT/UTF-8 parser input, so a snapshot taken in the middle of an escape
  sequence still restores exactly.
- `decoder_ready()` returns a renderable terminal at READY. After that, `decoder_next()` prepends one history page
  at a time. `history_rows` is known at READY, so the scrollbar is sized correctly straight away.
- The `COMPRESS_HISTORY` decoder option compresses scrollback as it restores.
- Ghostty's docs say live PTY data must be **multiplexed outside** the snapshot record sequence, which is the
  transport's job.
- Caveat: "format version 1 is WIP, no binary-compat guarantee". So the client and server must agree on the Ghostty
  revision (see §3.5).
- The Ghostty commit desktop-platform pins (`f9a3f24a`) already has `snapshot.h`. Current `main` adds roughly 270
  lines, including `COMPRESS_HISTORY`. **Bump the pin to current main** at project start.

The reference server likely also embeds a snapshot in-band in a VT stream, inside an authenticated APC
sequence, for CLI or "dumb terminal" attach. That's an inference, not verified.

### Terminal size: block ownership

- Each block has **at most one owner client**: `session.own_block {block_ids?, mode: "take"|"request"}` and
  `session.disown_block`.
- Every client sends its desired size. The server records them per client with timestamps:
  `terminal.size` returns `{columns, rows, cell_width_px, cell_height_px, owner, desired:[{client_id, columns, rows, updated_at}]}`.
- `terminal.resize`: "applied if the caller owns the block or the block has no owner. Otherwise it is remembered
  and applied when the caller becomes the owner."
- **Theme follows the owner too.** `set_theme` is remembered per client, and the owner's theme is used (any
  client's while the block is unowned).
- A client that disowns a block it doesn't own "only stops being a candidate". So there is a candidate list, and
  ownership falls back to another candidate.

### Control and data planes (verified)

- Control: JSON methods, each with a JSON Schema input/output, examples and validation notes. The API describes
  itself (`help.all`, `api list/describe/call`). The CLI and Lua are generated from it.
- Events: `seq`-numbered with no gaps. If an event backlog exceeds **8 MiB, the server closes the connection
  rather than drop events**. The client reconciles a snapshot plus events using `seq`.
- Structural mutations return a session `revision`.
- **Data plane is separate.** `data.connect {session_id, block_id, data_ref_id:"terminal", subprotocol:"silo.data.terminal.v1"}`
  returns a **single-use 16-byte ticket** (60 s, bound to the caller's principal). The client then opens a data
  connection: `HELLO(ticket)` → `WELCOME`, or `REJECT(reason)` (0x07 means subprotocol mismatch).
- `terminal.reset` notes: the server "waits up to 250ms for a **parser-ground boundary** so the same bytes follow
  earlier output". This is how out-of-band changes are spliced into the byte stream every client sees.

---

## 2. Our architecture

```
                         ┌──────────────── server (daemon, always on) ────────────────┐
                         │  session registry  (sessions/windows/layers/blocks, rev'd)  │
  GPUI client ──┐        │  block: terminal                                            │
  CLI client  ──┼─ conn ─┤    PTY actor ─ raw byte ring (monotonic offsets) ─┐  tee    │
  iOS (later) ──┘        │    libghostty-vt server copy (snapshot/status)    ▼         │
                         │  block: browser (state + tunnels)                           │
                         │  event bus (seq) · control API (schema'd) · auth/pairing    │
                         └─────────────────────────────────────────────────────────────┘
   conn = unix socket (local) | iroh QUIC (remote). One control stream + one data stream per attached block.
```

- **Client (per terminal block):**
  - Its own libghostty-vt, restored from a snapshot and then fed the same raw bytes.
  - Local renderer: desktop-platform's single-canvas GPUI painter.
  - Local key/mouse encoding, viewport, selection, search, IME and cursor blink.
- **Server (per terminal block):**
  - A PTY actor that exclusively owns the PTY and the authoritative libghostty-vt, with continuation tracking on.
  - A raw output ring with byte offsets, per-client sizes, ownership, and events (title/pwd/bell/OSC 7501/exit).

---

## 3. Sync protocol

### 3.1 Transport framing

Every stream (unix or iroh QUIC) carries length-prefixed frames: `u32 len | u8 kind | payload`.
- Control payloads are JSON.
- Data payloads are binary; snapshot bytes pass through untouched.

### 3.2 Control plane: decided

- JSON-RPC-style frames: `{id, method, params}` → `{id, result|error{code,message}}`, plus `{event, seq, payload}`.
- The method registry is Rust types with `serde` + `schemars`. That gives us `api list/describe/call`, JSON Schema
  and examples for free, and the CLI, Lua and agent tooling are generated from it.
- Events carry `seq` with no gaps. If the per-client queue exceeds 8 MiB, the server closes the connection; the
  client reconnects and calls `session.view` again.
- Mutations return `revision`.
- Error codes: `bad_request`, `not_found`, `method_not_found`, `conflict`, `unauthorized`, `timeout`.
- **Why not Ohara's HTTP-over-iroh:**
  - We need server push on the same connection, and a per-connection identity that controls attach and data tickets.
  - The same frames work on a unix socket and on a QUIC stream with no hyper/axum layer.
- A WebSocket listener carrying the same frames can be added later for a web client.

### 3.3 Data plane (one stream per attached block)

1. Control: `data.connect {block_id, subprotocol:"term/1"}` → `{ticket[16], expires_in_ms}`.
2. Open a new stream (a new unix connection, or a new iroh bi stream on the same connection).
3. Client → `Hello {ticket, ghostty_rev, snapshot_version, resume?: {epoch, offset}, cols, rows, cell_px}`
4. Server → `Welcome {epoch}` or `Reject {reason}`.

| Client → server | Server → client |
|---|---|
| `Input {bytes}` | `SnapshotChunk {bytes}` (raw GHOSTSNP stream, split into frames) |
| `Resize {cols, rows, cell_px}` | `Output {offset, bytes}` |
| `Ack {offset}` | `SizeChanged {cols, rows, owner}` |
| | `Exited {code}` |

Clipboard layers: remote clients send `ClipboardPush` before a paste so programs that read the host's clipboard directly see it (NSPasteboard on macOS, the real `wl-copy`/`xclip` with a display), and macOS hosts send their own clipboard changes back to remote clients. Headless hosts have no system clipboard: the `pbpaste`/`xclip`/... shims in `<SILO_HOME>/shims` ask clients through `clipboard.read`/`clipboard.write`. OSC 52 always reaches every client.

### 3.4 Attach algorithm (server side, inside the PTY actor so nothing races)

1. **Resume** if `resume.epoch == epoch` and `resume.offset >= ring.start`: send `Output` from that offset. No
   snapshot is needed (laptop sleep, network blip).
2. **Otherwise snapshot:**
   - Between reads, set `base = ring.end`.
   - `ghostty_snapshot_encode` streams into `SnapshotChunk`s, in a background task that writes from a terminal copy
     if encoding history turns out slow (verify in Phase 0).
   - Any new PTY output queues as `Output{offset >= base}`.
   - The client decodes until `ready()`, applies `Output` frames from `base` in order, and renders.
   - It then keeps calling `next()` to prepend history pages while live output continues. Ghostty supports this
     "ready first, then incrementally prepend" mode; confirm it interleaves with `vt_write` (Phase 0 test).
3. **Fall behind:** if a client's unacked window passes the ring start (slow link, `cat huge.log`), the server
   drops its backlog and re-snapshots (Mosh-style skip-ahead). Fast clients are never slowed by slow ones.
4. **Out-of-band changes** (reset, theme) are applied only at a **parser-ground boundary**
   (`ghostty_terminal_vt_write_until_ground`), so every client sees the same byte order.

### 3.5 Version skew

No version numbers and no fallbacks. Every hello carries `BUILD`, a compile-time hash of the workspace sources,
`Cargo.lock` and `GHOSTTY_REV`.
- **Same build:** connect; snapshots are always native.
- **Different build:** the server rejects the hello. The app shows "Different server build" with **Upgrade Server**,
  which hot-upgrades the running server in place (§5), keeping every session.

### 3.6 Terminal size and multiple clients: decided (whoever types)

One PTY has one size. It follows the people typing in the block, never who is looking at it.

- Every client always reports its desired size and theme; the server stores the latest per client.
- **The size is the smallest columns and the smallest rows among the clients that typed in the block lately**
  (`block.rs`, `sizers_after`, `SIZER_WINDOW` = 30 s):
  - One person typing: their own size, on whichever machine they type.
  - Two people typing in the same terminal: what both panes show whole. Neither reflows under the other.
  - The set is looked at only when input arrives (or a typing client's pane changes size), never on a timer or on
    focus. Someone idle leaves it at the other's next keystroke; if everybody goes quiet, nothing changes.
  - The server does this from the input itself: no call from the client, so no client can get it wrong. Input is
    what goes to the program over a client's data stream: keys, pastes, clicks, the wheel. Focus reports (mode 1004)
    and the pointer merely passing over a pane (buttonless motion, mode 1003) are not, and neither is
    `terminal.send` (scripts and agents never size a block).
- **Nobody typed yet:** the first client that shows the block gets it (`own_block mode=request`), at its size.
- **"Take size"** (`own_block mode=take`) is the explicit override: that client alone, whoever typed before. The
  app sends it only from that button; `silo attach` sends it when it attaches to type.
- **When a client disconnects or disowns**, the others typing keep the block (it grows back to what they share);
  with none left, ownership goes to the most recent remaining candidate.
- `BlockInfo.owner` is who the size is attributed to (the first of those sharing it); `BlockInfo.sizers` names
  everyone while it is shared. The theme follows the last client that typed (the driver), as before.
- A pane whose grid is someone else's:
  - smaller than the pane: ruled off, the rest filled;
  - larger: the text is scaled down until the grid fits, as far as 60 %, then cut off around the cursor
    (`pane.rs`, `Fit`);
  - with a badge, "sized by <client>" or "size shared with <client>", and a one-click "Take size".
- **Browser blocks** have an owner too (whose engine's state is the block's, PHASE6): the app takes one when the
  user clicks or types in the page, and only claims an unowned one on focus.
- History: until `size_by_input` the app took a block (`mode=take`) whenever a pane gained focus. Focus was shared
  (§3.8), so one person's click made the other's app take, and resize, the terminal. Apps still do that against
  servers without the feature.
- Why smallest, not last typist: with two people in one terminal, "last typist wins" reflows it at every
  handover. tmux's objection ("smallest punishes the big screen") does not apply here: only people typing in
  that block count, not everyone attached to the session.

### 3.7 Persistence

- **Session tree:** saved on the server (sqlite or JSON). On server restart, sessions and layouts come back, but
  processes can't, except programs that reported how to resume them (OSC 7577, [`RESUME.md`](RESUME.md)): the
  fresh shell runs that command at its first prompt.
- **Terminal contents:** a periodic `ghostty_snapshot_encode` of each terminal to disk, encrypted at rest with a
  per-host key.
  - After a crash or reboot, a block reopens showing its old screen and scrollback ("restored, process exited").
  - The same files serve hot upgrades.
- **Client:** a disk cache per server (session tree plus last snapshot per block), for instant UI on launch and
  offline display.

### 3.8 Views: each app's own tab, focus and zoom

The tree is shared: tabs, splits, ratios, floats, parked blocks. Where each person is looking is not.

- A **view** is one app's shown tab, the focused block of each tab (with its focus history) and each tab's zoom.
  An app names its view in the hello (`ClientHello.view`, feature `views`): an id made once per install
  (`$SILO_HOME/view-id`), so a Mac comes back to where it was, on every server. All windows of one app share it.
- `session.changed` and `session.view` carry the receiver's own view; the wire shape is unchanged
  (`SessionInfo.active_window`, `WindowInfo.focused`, `.zoomed`). An app keeps following "the server's focus": it
  is only ever told its own.
- **Clients without a view** (the CLI, scripts, Lua, agents, apps from before) see and move the view of the
  user's most recently active app, the rule `app.*` requests already use. `silo split` typed in a pane focuses
  the new block in the app it was typed in, and nowhere else.
- Server side (`views.rs`): a session's own fields hold the view of whoever acted last; `Registry::enter` loads
  the caller's before a layout call, and every other view is brought back in line with the tree after each
  change (a closed block: that view's own previous block; a closed tab: where the closer is).
- Views are saved with the tree. A session keeps those of connected apps plus the 8 most recently used others.
- A guest's view (a share link, a paired device with a grant) is keyed under its grant: it cannot name the
  owner's.
- Not built: "Follow <name>", which would show another view's tab and focus on purpose.

---

## 4. Transport, identity, auth

- **Local:** a unix socket at `~/Library/Application Support/<name>/server.sock` (macOS) or
  `$XDG_RUNTIME_DIR/<name>/server.sock`, mode 0600.
  - The peer uid is checked with `getpeereid`/`SO_PEERCRED`, and the principal is recorded as `uid N over unix`.
  - `runtime.json` + `start.lock` for discovery (the Ohara pattern). Adoption is checked with the hello token
    (`ClientHello.token`, a shared secret) plus the peer-uid check; no HMAC challenge.
- **Remote:** iroh `=1.3.0` (newest release; MSRV 1.91, so `silo-transport` sets `rust-version = "1.91"`),
  in the `silo-transport` crate. Server identity is a persistent EndpointId whose secret lives in
  `<home>/state/iroh/key` (same 0600/no-symlink rules as the snapshot key, separate file). One endpoint per
  process; the server runs one `Router` with ALPNs:
  - `silo/ctl/1`: the control stream is the first bi stream. Data streams are opened as extra bi streams on the
    same connection, each starting with `Hello(ticket)`. A QUIC stream is only visible to the peer after its
    first write, so the opener always speaks first.
  - `silo/tunnel/1`: port forwarding for browser blocks (reserved, not served yet).
  - Relays: our own by default (`silo_transport::RELAYS`: Mumbai, Frankfurt, N. Virginia; shared with Meet, whose
    repo has the setup in `infra/relays` and `docs/RELAYS.md`) plus n0 DNS/pkarr lookup, one custom relay URL, or
    disabled (direct/mDNS only). Ours are asked for the public address on UDP 3478, not iroh's 7842: some routers
    map 7842 to a public port that peers cannot use, which kept those connections on the relay.
    mDNS on the LAN is a separate on/off flag. Multipath handles Wi-Fi ↔ cellular.
- **Pairing:** Ohara-style tickets, bound to `connection.remote_id()`, with owner vs paired-device permissions.
  The invite string is `silo1` + lowercase unpadded base32 of postcard `{EndpointAddr, secret: [u8; 32]}`;
  malformed strings are rejected.
- **Machine linking:** both flows end in the `host.offered` event (`HostOffer {ticket, name, endpoint_id,
  source}`), sent to local (owner) clients only since it carries a pairing ticket; the app turns it into
  "add this host".
  - SSH auto-detect: shells get `LC_TERMINAL=silo` (ssh forwards `LC_*`). A `silo` on the far side prints the
    private OSC `ESC ] 7717 ; offer ; <silo1 ticket> ; <hostname> (BEL | ST)` (`silo_proto::offer::osc`). The
    server's block actor strips it from PTY output (`OfferScanner`, split-safe, 2 KiB cap) and raises valid
    tickets with `source: terminal {block_id}`, each ticket once per block, at most 3 per minute.
  - Join (reverse pairing): `pair.create {purpose: "join"}` mints an invite that pairs nothing; the redeeming
    connection may only call `host.offer {ticket, name}` once (`silo_client::offer_host`), raising
    `source: join {invite_id}` (`PairInvite.invite_id` lets the inviter recognise its own invite).
- **Remote build mismatch:** a remote server with a different `BUILD` is shown as "Different server build"
  with no Upgrade button. It is updated on its own machine by running the new CLI there (CLI takeover, §5).
- **Later:** SSH-key auth. The login server that maps devices to unix accounts is Phase 8
  ([`LOGIN_SERVER.md`](LOGIN_SERVER.md)).

---

## 5. Daemon lifecycle and packaging

- The server crate builds both a library and the `<name>` binary, which is server and CLI in one.
- **macOS app:**
  - Bundles it as an app of its own, `Silo.app/Contents/Helpers/Silo Server.app` (`Contents/MacOS/silo`, bundle id
    `xyz.nitish.silo.server`, dev `SiloDev Server.app`/`xyz.nitish.silo.dev.server`, `LSUIElement`, usage strings
    worded for terminal programs, signed with the entitlements those programs may need under the hardened runtime).
    macOS privacy controls (TCC) charge a request to the *responsible process*, inherited parent to child unless a
    launcher disclaims it; every shell descends from the server, so the server and the otto daemon (`silo server`,
    `silo otto server`) re-execute themselves in place disclaimed when they are not their own
    (`silo-cli/src/disclaim.rs`; launchd jobs already are; `silo server --daemon` does it in its final process after
    the forks that detach it, since the pre-fork pid it would otherwise leave responsible exits), and prompts and System Settings name Silo Server
    whoever started it.
  - **One server bundle on every Mac:** `Silo Server.app` is self-contained: `Contents/MacOS/silo` (server, CLI and
    otto, `silo otto …`) and the menu-bar agent inside it, `Contents/Helpers/Silo Menu Bar.app`
    (`Contents/MacOS/silo-menubar`, bundle id `xyz.nitish.silo.menubar`, dev `SiloDev Menu Bar.app`/
    `xyz.nitish.silo.dev.menubar`, `LSUIElement`, the app's icon, no entitlements; a bundle of its own so AppKit and
    Launch Services never take it for Silo.app). Silo.app ships it as `Contents/Helpers/Silo Server.app` (and no other
    helper or otto binary); the macOS release asset `silo-macos-aarch64.tar.gz` is the same bundle, stapled, for
    server-only installs. "Open Silo" in the agent opens the `.app` holding its server bundle, else (the runtime copy)
    the installed app by id.
  - **Runtime copy:** whichever way it was installed, the server runs from `<SILO_HOME>/runtime/Silo Server.app`
    (`silo_client::runtime`): Silo.app copies its helper there at launch under launchd; a server-only install
    (install.sh) unpacks the release's bundle and its hidden `silo install` copies it there; `silo up` run from any
    server bundle does the same. Copies are swapped in atomically when they differ (whole bundles: their signatures
    seal them) under `runtime.lock`, so nothing holds the source open and moving to a new build is a hot upgrade.
    Anything else in `runtime/` that no process runs from is removed (`runtime::collect`). The launchd job, the
    menu-bar agent (started by the runtime server) and the CLI links (`<SILO_HOME>/bin/silo` → the runtime `silo`,
    `~/.local/bin/silo` → that) all use this copy, so installing Silo.app on a server-only Mac later finds the same
    path, launchd job, bundle id and state. A new menu-bar agent replaces the one `menubar.lock` records if that is
    of another build and its process is still named `silo-menubar`.
  - **Updates:** the newest copy wins. With Silo.app installed the app owns the server bundle: `silo update` updates
    the app (and, with no app running, installs its server bundle and lets it take over); a server-only Mac's
    `silo update` and `silo remote upgrade` fetch the release's `Silo Server.app`, check it (version, `codesign
    --verify --deep --strict`, the installed bundle's signer and identifier), swap it in and run its `silo up`. A
    bare binary never goes into the signed bundle, so `--local` and `--binary` are refused for Macs; over ssh a Mac
    reruns install.sh for the release.
  - **Launch = `silo up` (done):** a release Silo.app in (~)/Applications, on a disk image or translocated, with the
    default state dir installs or refreshes the launchd agent for its runtime `silo` (shared `silo_client::service`),
    taking over or adopting a running server live, points `<SILO_HOME>/bin/silo` at that `silo` and links
    `~/.local/bin/silo` to it when that dir exists. Shells of a runtime-dir server get `<SILO_HOME>/bin` on `PATH`.
    Anything else (`SILO_HOME`, dev and debug builds, a bundle in a cargo target dir) starts a plain server; Stop
    disables the agent until the next launch.
- **Channels (release and dev builds):** whether a build is the installed Silo or a development build is fixed
  when it is compiled, never guessed at run time: `SILO_CHANNEL=release` makes a release build
  (`scripts/bundle-macos.sh` and `.github/workflows/release.yml` set it); unset or `dev` is a dev build (`cargo
  build`, `cargo test`, `scripts/dev-bundle.sh`); any other value fails the build. `crates/silo-channel` holds
  `Channel`/`CURRENT` and the home rules, re-exported as `silo_proto::CHANNEL` and by `otto-proto`; every per-user
  name follows it, so a dev build and the installed Silo never share state, a server, otto or sign-ins:

  | | release | dev |
  |---|---|---|
  | Silo home (`silo_proto::paths::home`) | `~/Library/Application Support/silo`, XDG state `silo` | `…/silo-dev`, XDG state `silo-dev` |
  | otto home (`otto_proto::paths::home`) | `…/otto-silo` | `…/otto-silo-dev` |
  | App cache (`paths::app_cache`) | `~/Library/Caches/silo` | `~/Library/Caches/silo-dev` |
  | launchd job / systemd unit | `dev.silo.server` / `silo.service` | `dev.silo.server.dev` / `silo-dev.service` |
  | Bundle id (app, helpers) | `xyz.nitish.silo`, `xyz.nitish.silo.helper*` | `xyz.nitish.silo.dev`, `xyz.nitish.silo.dev.helper*` |

  Everything else lives in a home: socket, `runtime.json`, locks, logs (`server.log`, `app.log`, `web/cef.log`), the
  browser profiles (`<home>/web`), shell integration, shims, `runtime/` copies, `bin/silo`, the menu-bar lock,
  paired devices (`state/`), and otto's db and sign-ins (`<otto home>/auth/auth.json`; nothing goes to the
  keychain, and Chromium runs with a mock keychain). The otto config dir (`~/.config/otto-silo`: agents, skills,
  hooks, `mcp.json`) is user-written configuration and stays shared.
  - `SILO_HOME` / `OTTO_SILO_HOME` still override (tests, `scripts/ui-env.sh`), except that a build given the other
    channel's default home (a Silo terminal exports the installed app's `SILO_HOME`) refuses it, warns and uses its
    own; the app also rewrites the variable for the server, menu-bar agent and otto it starts.
  - The server's channel is in the hello (`ServerHello.channel`), `runtime.json` and the live upgrade's `Transfer`
    (absent = release: every older build is one). A successor refuses another channel's server on `runtime.json`
    before `SILO-UPGRADE 1` and on the `Transfer` before `READY` (the old server re-adopts); `silo up`, the app and
    "Upgrade" refuse it before acting (`silo_proto::OtherChannel`); the app does not use it. The old server cannot
    tell a successor's channel (the upgrade line is frozen), so a pre-channel release successor is not refused by a
    dev server.
  - `silo --version` ends in ` dev` for a dev build; the release workflow and `dev-bundle.sh` check it.
  - Dev state from before channels is in `/tmp/silo-dev` (the old SiloDev home); it is not migrated. A dev build
    starts with no sessions and no sign-ins.
- **Server modes:**
  - Personal: auto-exits about 10 s after the last session and client, unless started explicitly.
  - Login mode: Phase 8 ([`LOGIN_SERVER.md`](LOGIN_SERVER.md)).
- **Hot upgrade:** `silo server --takeover` connects to the running server with the fixed line `SILO-UPGRADE 1`.
  The old server freezes every block, checkpoints it at an exact byte boundary, and passes the tree, checkpoints,
  PTY masters, lock and listener over `SCM_RIGHTS`. The successor adopts them (same PIDs, same epochs and offsets,
  so clients resume without a gap) and replies `READY`. Before `READY` any failure aborts and the old server
  re-adopts everything; shells are never hung up. Once it tries `READY` the successor keeps everything; the old
  server resumes only if the successor closed without writing a byte, and otherwise (`READY`, or a read it cannot
  trust) exits, so two servers never run the same programs.
- Packaging, signing and notarization: `scripts/bundle-macos.sh` and `.github/workflows/release.yml` (no xtask).
  Linux ships tarballs and a systemd user unit. deb and rpm packages are deferred (release work).
- **Install and service (done):** the release workflow publishes `silo-<os>-<arch>.tar.gz`; `install.sh` installs it
  to `~/.local/bin` and runs `silo up`. `silo up`/`down`/`status` manage the server as a user service (systemd user
  unit or launchd agent, generated by the CLI; `server --adopt` takes over a running server); re-running `up` after
  installing a new build upgrades live.
- **Linking machines (done):** `silo join <ticket>` offers this machine's server to the one that made the join
  invite; `silo remote install <ssh-target>` installs silo over SSH, joins and adds the host; `silo up` over SSH from
  a Silo terminal offers the machine inline (OSC 7717).

---

## 6. Browser blocks

- **Default:**
  - The engine runs on the client: CEF windowless, composited into GPUI. On macOS, CEF's accelerated paint gives an
    **IOSurface**; wrap it as a CVPixelBuffer and use the fork's existing
    `2b9064d7 Draw 32BGRA CVPixelBuffer surfaces via CVMetalTextureCache`.
  - Block state lives on the server: URL, history, title, favicon, zoom, profile.
  - `localhost`/private-network requests are tunneled over iroh `tunnel/1` to the server machine.
- **Later:** a server-side headless Chromium flavor driven over CDP, for agents.
- **Port from desktop-platform:** `web-runtime`/`webview`. On macOS, swap the Linux runtime script for a CEF macOS
  distribution and DMA-BUF for IOSurface, and add an IME bridge (missing there).

---

## 7. Reuse

| From | Reuse |
|---|---|
| Ghostty upstream | libghostty-vt incl. **snapshot encode/decode, continuation, write-until-ground, compress** |
| desktop-platform `terminal-vt` | Zig build script, `build.rs` static link, C adapter + Rust FFI. **Extend the adapter with snapshot/continuation**, or switch to the `libghostty-vt` crate (0.2.2) if it covers them |
| desktop-platform `terminal-session` | PTY actor, bounded queues, launcher self-exec. **macOS port:** kqueue `EVFILT_PROC` instead of pidfd, `posix_openpt` etc. |
| desktop-platform `terminal-renderer`/`terminal-ui` | GPUI single-canvas painter, background shaping, IME bridge |
| desktop-platform `web-runtime`/`webview` | CEF sessions, frame pump, input (port to macOS) |
| torrz/Ohara | crate split, `ServerConnection` trait idea, discovery/HMAC, iroh pairing + Router, xtask packaging |

**GPUI pin: decided.** Use `nitishxyz/zed@b36b2e8276c7` (current `torrz/glass` head). desktop-platform's
`e429a0bf` is its direct ancestor (6 commits behind), so **no merge is needed**. The 6 newer commits add Metal
backdrop blur, squircle corners, paint-only scale, macOS 26 blur, bicubic sampling, and CVPixelBuffer surfaces
(needed for CEF on macOS). Track `torrz/glass` by rev.

---

## 8. Workspace layout

```
crates/
  silo-channel     release or dev build, fixed at compile time; per-channel home rules
  silo-proto       wire types: control methods (+schemars), events, data frames, access needs, protocol.json
  silo-transport   unix and iroh connections, identity, pairing and share tickets, tunnels
  silo-store       encrypted storage: host key, AEAD envelope, atomic IO, snapshot store
  silo-vt          libghostty-vt build, C adapter (snapshot/continuation) and safe API
  silo-pty         PTY open, launcher, child supervision (macOS kqueue, Linux pidfd)
  silo-server      the daemon: registry, blocks, PTYs, access rules, control API, persistence, hot upgrade
  silo-client      control connection, discovery and spawn, data streams, terminal mirror, tunnel dialer
  silo-tools       agent tools over a control connection (terminal_*, browser_*)
  silo-cli         the `silo` binary: server, CLI, MCP, `silo otto`
  silo-latency     latency harness: UDP delay proxy, keystroke bench
  silo-lua         Lua 5.4 runtime for init.lua, actions and scripts (Phase 8, LUA.md)
  silo-login       the login server: devices to unix accounts (Phase 8, LOGIN_SERVER.md)
  silo-render      terminal rendering for GPUI: cell geometry, runs, cursor, sprites
  silo-app         the macOS app (GPUI)
  silo-web         CEF browser blocks (macOS, windowless, IOSurface paint)
  silo-voice       on-device voice typing (whisper.cpp)
  silo-menubar     the menu-bar agent inside Silo Server.app
  otto-llm         provider clients and the model interface
  otto-proto       otto's wasm-safe wire contract and paths
  otto-store       durable session journal and projections
  otto-tools       the tool model and built-in tools
  otto-core        the agent runtime: turn engine, approvals, subagents, hooks, skills
  otto-mcp         MCP client
  otto-media       image, video and audio generation tools
  otto-server      the otto daemon
  otto-client      otto daemon connection and session projection
  otto-silo-tools  silo-tools as otto tools
  otto-cli         the `otto-silo` CLI, embedded as `silo otto`
```

The app and its app-only crates (`silo-app`, `silo-web`, `silo-voice`, `silo-menubar`) build on macOS only.

Window material (`app/src/material.rs`): Solid, or Frosted (compositor blur behind veils). Frosted renders only where
`blur_supported()` holds and transparency is not reduced; otherwise the window is solid and the choice is kept. macOS
always qualifies, falling back while Accessibility › Reduce transparency is on (observed via NSWorkspace). Windows 11
(build 22000+) and blurring Linux compositors (KDE) qualify once the GUI runs there; until then they report unsupported.
Frosted is one material: titlebar, gutters and every card are one veil at one per-frame alpha (never stacked), raised
until all text, the terminal foreground included, reads at 4.5:1 over the theme background, black and (lifted) white.

---

## 9. Phases

**Phase 0 — spikes (macOS)**
- Build libghostty-vt at the current Ghostty main with Zig 0.16. Port `terminal-vt` and `pty` to macOS.
- Snapshot round trip in Rust, ported from `example/c-vt-snapshot`. Checks:
  - snapshot taken mid-escape-sequence;
  - alt screen + kitty keyboard + mouse modes;
  - incremental history prepend **interleaved with live `vt_write`**;
  - encode time for 10k/100k lines.
- Differential fuzz test (`A` → snapshot → `B`, keep feeding both; render frames must match). This gates Phase 1.
  Built: `silo-vt/tests/differential.rs` (200 cases by default; `-- --ignored` runs `SILO_FUZZ_CASES` from
  `SILO_FUZZ_SEED`).
  - **Open, upstream Ghostty:** with a scrollback byte limit below about 16 MiB, a reflow resize prunes history
    differently on a restored terminal than on its live source (minimal case: 56×43 grid, `scrollback_bytes`
    258 201, write `ESC[65H h ESC[d`, snapshot and restore, resize both to 104×10 then 85×27: live keeps 60 rows,
    restored 33). Silo's default (16 MiB) is not affected. The seeds that hit it are pinned out (`UPSTREAM` in
    `differential.rs`); `byte_limited_history_after_reflow` asserts the divergence and fails once upstream fixes
    it. Random-seed long runs can still hit it.
- GPUI app skeleton on `b36b2e82` with the terminal canvas.

**Phase 1 — local, one terminal block**
- Daemon, unix socket, adopt/spawn.
- Control: `session.create/list/view`, `data.connect`. Data: hello/snapshot/output/input/resize.
- Quit the app, reopen it, get the same shell back.

**Phase 2 — the multiplexer**
- Windows (tabs), split layouts, floating layers, zoom, labels, focus.
- Revisioned tree + seq events + schema'd API + CLI (`ls/new/attach/send/capture/api/events`).
- Ownership and size policy.

**Phase 3 — robustness**
- Offset resume, skip-ahead, multiple clients, client cache.
- On-disk encrypted snapshots, restore after crash, hot upgrade.

**Phase 4 — remote**
- iroh `=1.3.0` transport + identity (`silo-transport`), pairing, multi-server UI, relay config,
  Linux server + systemd.
- Remote build mismatch: "Different server build", no Upgrade button; update via the server's own CLI takeover.

**Phase 5 — latency**
- Predictive local echo (Mosh algorithm) for remote servers.
- Keystroke-to-photon measurement at 0, 50 and 150 ms RTT.

**Phase 6 — browser blocks** (CEF on macOS, server-held state, tunnels)

**Phase 7 — platform** (see `docs/PHASE7.md`)
- In order:
  - access rules: grants `{who, scope, rights}`, one need table, streams included;
  - one API: every app command is a method, `app.*` forwarded to an app, `silo do` from `api.describe`;
  - server-side block status (OSC 7501, 9;4, 9/777, 133, RIS), including whether a block is busy;
  - notifications on every device;
  - OSC 133 prompt features, and confirm before closing a busy block;
  - Silo-to-Silo sharing (`silos1` tickets in a URL fragment);
  - agent safety (approvals, scoped tokens, attribution).
- Deferred: agent skill, web client, iOS client. The MCP server is built (`silo mcp`); Lua and the login server are
  Phase 8.

**Phase 8: scripting, the login server, smaller gaps** (see [`docs/PHASE8.md`](PHASE8.md))
- Lua config, actions and scripts: `init.lua` on each server, keys, ⌘P actions, reactions, `silo do`
  ([`LUA.md`](LUA.md), `silo-lua`).
- The login server: one machine, several people, each as their own unix account ([`LOGIN_SERVER.md`](LOGIN_SERVER.md),
  `silo-login`).
- Smaller gaps: a page for share links, `silo share`, flaky tests, Linux CI for otto and clippy, browser find,
  file chooser and permission prompts, the app's relay setting, MCP elicitation.
- Deferred: deb and rpm packages; offering to rerun the last command after a crash restore (programs that report
  how to resume them come back: [`RESUME.md`](RESUME.md)); screen-reader support;
  PAM sessions; block plugins; a home-server setting for iPad and phone clients.

---

## 10. Decisions

| Question | Decision |
|---|---|
| Snapshot accuracy | Use upstream `ghostty_snapshot_*` + continuation + write-until-ground. No custom state dump. Bump the Ghostty pin to current main. |
| Terminal size | Block ownership: owner's size and theme apply; app takes on focus/input; passive clients request; fall back to the most recent candidate. |
| Control protocol | Length-prefixed JSON-RPC frames over unix/iroh streams, schemas from `schemars`, seq'd events, 8 MiB overflow closes the connection. A separate per-block binary data stream authorized by single-use tickets. |
| GPUI pin | `nitishxyz/zed@b36b2e82` (`torrz/glass`); already contains desktop-platform's rev. |
| Platforms | macOS first (client + server). Linux server in Phase 4. |

## 11. Name ideas

**weft**, **moor**, **tether**, **hearth**, **loom** (loom is crowded). Check crates.io, domains and
trademarks before choosing.
