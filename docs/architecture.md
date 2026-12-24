# Manguesechee Architecture

Each machine runs a per-user agent. The agent listens for incoming connections and can also initiate outgoing ones. The **controller** captures physical input and the **peer** injects it into its desktop. These roles describe a connection. A machine can serve both roles through separate connections.

The desktop app and CLI are independent clients of the local agent. Closing the app leaves the agent and its network sessions running. For setup and commands, see the [usage guide](usage.md).

## System overview

```text
Controller                                       Peer
──────────                                       ────
Keyboard and mouse                               Wayland or X11 desktop
        │                                                  ▲
        ▼                                                  │
/dev/input/event* (evdev)                        /dev/uinput
        │                                                  ▲
        ▼                                                  │
manguesechee-agent ◄────── TLS 1.3 over TCP ──────► manguesechee-agent
        ▲                  default port 24800              ▲
        │ Unix socket                                      │ Unix socket
        ▼                                                  ▼
Desktop app and CLI                              Desktop app and CLI
```

The arrows between agents carry control messages, input events, and clipboard data. A separate TLS connection to the same listening port can carry files. Optional mDNS discovery uses UDP 5353.

## Workspace

| Crate | Responsibility |
|---|---|
| [core](../crates/manguesechee-core/src) | Configuration, input events, topology types, network messages, and local IPC schemas. |
| [agent](../crates/manguesechee-agent/src) | Session management, routing, edge detection, clipboard synchronization, file transfers, and the IPC server. |
| [input](../crates/manguesechee-input/src) | Raw evdev mouse/keyboard capture, libinput touchpad processing, uinput injection, hotkey matching, and display detection. |
| [network](../crates/manguesechee-network/src) | TCP listeners and connections, TLS identities, message framing, and mDNS. |
| [ui](../crates/manguesechee-ui) | Slint desktop views, pairing prompts, settings, and the StatusNotifierItem tray. |
| [cli](../crates/manguesechee-cli/src/main.rs) | Command parsing, IPC requests, service management, and JSON or Waybar output. |

## Discovery and connections

When discovery is enabled, the [discovery task](../crates/manguesechee-agent/src/discovery.rs) advertises and browses `_manguesechee._tcp.local.`. It updates the peer list without granting trust. Disabling discovery stops both operations and leaves direct connections available.

- [Address selection](../crates/manguesechee-network/src/discovery.rs) picks one endpoint per resolved service. It prefers IPv4, then IPv6, and skips unspecified, loopback, multicast, and IPv6 link-local addresses. The mDNS results lack the interface index needed for link-local IPv6.
- [Connection helpers](../crates/manguesechee-network/src/connection.rs) use a dual-stack listener when available, with an IPv4 fallback. Manual addresses default to port 24800. Link-local IPv6 requires a numeric scope, for example `[fe80::1%2]:24800`.
- The [connection manager](../crates/manguesechee-agent/src/main.rs) normalizes addresses and runs one outbound attempt per normalized endpoint, including during retry delays. It retries after three seconds while the address remains in the peer list and no disconnect was requested.
- With `input.enabled` set, the agent connects to configured addresses at startup and can initiate a reverse connection after accepting a controller. The [server](../crates/manguesechee-agent/src/server.rs) combines the incoming IP address with the listening port advertised by the peer.

## Transport and pairing

Both control and file sockets start with TLS 1.3. The [transport](../crates/manguesechee-network/src/transport.rs) frames each [protocol message](../crates/manguesechee-core/src/protocol.rs) as a four-byte big-endian length followed by a bincode payload. The reader rejects frames over 64 MiB.

1. Each agent loads or creates its [self-signed certificate and private key](../crates/manguesechee-network/src/tls.rs) in the configuration directory under `tls/v2/`. Both sides present a certificate.
2. On a control connection, the agents exchange `ControlIdentity` messages and look up the peer ID and certificate fingerprint in `known_peers.json`. A conflicting identity stops the handshake.
3. The [session code](../crates/manguesechee-agent/src/session.rs) exchanges `PairingState`. If either side lacks a verified record, both sides display the same six-digit code derived from the TLS session. Each user has 120 seconds to approve their local request. Each request has its own ID.
4. Both sides send `SessionReady` and wait for the other side before saving the verified identity and registering the session. They exchange `FileTransferStatus` before reporting a connection to the UI or CLI.

An authenticated control session owns its associated file sockets. A separate `FileSession` must present a ticket derived from that open control session and the same peer certificate. Closing the control session closes its file sockets. Forgetting a peer also removes its local trust record and saved layout entry.

## Input routing

The [router](../crates/manguesechee-agent/src/routing.rs) starts one set of [capture workers](../crates/manguesechee-agent/src/capture.rs) when the first outbound route registers, and reopens devices that are unplugged or plugged in. It keeps a route per authenticated peer ID and at most one active destination. A connected peer can remain idle while the user works locally.

1. Ordinary relative mice and keyboards are discovered and read directly from `/dev/input/event*` through evdev. Their existing per-device workers, raw button/key translation and dynamic `EVIOCGRAB` ownership are retained. Touchpads are excluded from this raw mouse path.
2. One Smithay `input`/libinput udev context is assigned to the desktop seat (normally `seat0`). Libinput owns touchpad contact interpretation, tap/button synthesis, scroll methods, natural-scroll direction and device quirks. Manguesechee forwards libinput's accelerated motion deltas directly, matching the controller's native pointer behavior. Pointer-event timestamps are used only to preserve spacing between button transitions when libinput batches synthetic clicks; motion and scrolling are forwarded without timestamp replay. Only explicit `[input.touchpad]` TOML values override a device setting; omitted values leave its native default unchanged. The context runs on a dedicated OS thread because libinput's Rust objects are not `Send`.
3. Libinput's `open_restricted` callback opens devices on the seat. Manguesechee duplicates event descriptors temporarily and promotes pointer devices tagged by udev with `ID_INPUT_TOUCHPAD=1`. Each duplicate shares the same evdev client as libinput's original descriptor, so `EVIOCGRAB` can be toggled without replacing libinput's event reader. Touchpads are grabbed only during forwarding and released on local return, emergency escape, worker loss and shutdown. A touchpad hotplugged while forwarding is grabbed in its `DeviceAdded` handling before its pointer events can be forwarded.
4. The [hotkey matcher](../crates/manguesechee-input/src/hotkeys.rs) handles switching, cursor lock, and emergency release before forwarding. During handoff, the router sends `ReturnControl` to the previous peer and `EdgeCrossed` to the destination. Nothing is forwarded until every mouse, keyboard and touchpad reader confirms the same grab epoch. Held modifiers are replayed to the new destination. A controller follows each takeover with a `Ping`, and ignores returns sent before the matching `Pong`. The peer processes input only while it has control, using [virtual input devices](../crates/manguesechee-input/src/uinput.rs).
5. Returning control, losing the active route, or pressing **Ctrl+Alt+Escape** releases local capture. The peer releases held keys and buttons on handoff, and times out after five seconds without a message while it has control. Each machine has one injection seat: a second controller is refused with `ReturnControl`.

The input crate links dynamically to libinput and libudev. The prebuilt Linux archive therefore requires compatible runtime versions of both libraries. The integration uses udev seat discovery and does not require compositor-specific touchpad configuration.

### Edge detection and layout

Each agent has one per-machine [edge detector](../crates/manguesechee-agent/src/edge.rs), shared by local routing and inbound input handling. It tracks relative motion delivered to that machine, clamps its estimate at a crossed screen boundary, and applies the configured corner dead zones, approach speed, and dwell time. Successful and cooldown-suppressed crossings keep the estimate at the boundary rather than moving it to an artificial inset. Entry and return transitions arm cooldowns without rewriting the machine's existing pointer estimate.

For a horizontal crossing, the protocol carries the normalized perpendicular ratio `y / (height - 1)`; for a vertical crossing it carries `x / (width - 1)`. This value is resolution-independent metadata and continues to travel with edge and return messages. It is not an absolute cursor warp: the receiving desktop keeps its own current pointer position. The current Linux injector emits relative `REL_X`/`REL_Y` events, and the generic Wayland client protocol exposes pointer events in surface-local coordinates rather than a compositor-global pointer position. A compositor-neutral way to query or set the global cursor is therefore not available to this input path. Exact normalized cursor placement across machines requires a separate absolute-pointer backend with appropriate platform support and permissions; relative motion is deliberately not scaled or replayed to approximate one.

The detector starts from a screen-center estimate because the current generic input path cannot query the actual pointer position at agent startup. The estimate is maintained consistently across local and remote input after that point, but it cannot correct an unknown initial offset or compositor-specific pointer acceleration/scaling. These limitations are important when interpreting edge thresholds and cross-resolution behavior.

Screen detection prefers logical desktop geometry from KScreen, wlroots `wlr-randr` (including enabled output positions, transforms, and scale), or X11 `xrandr` (all connected output rectangles, including negative offsets). DRM modes are only a final fallback: they describe physical connector modes and may not match the selected logical desktop dimensions or multi-monitor layout. The detected size is the bounding rectangle of enabled outputs; gaps between displays are not modeled.

Grid coordinates belong to the local layout. A targeted `TopologySync` message carries the relative direction so the peer can record the opposite side. It does not replicate the entire grid.

## Clipboard and file delivery

One [clipboard watcher](../crates/manguesechee-agent/src/clipboard.rs) per agent checks the desktop selection every 350 ms while sharing is enabled. It records the initial selection, compares exact content to avoid echoes, and sends each change once to each connected machine. It forwards nonempty text up to 5 MiB. Desktop helper processes have a two-second deadline. Available backends include `arboard`, `wl-clipboard`, and `xclip`.

Only a selection offered as a file list is treated as files; [file_clipboard.rs](../crates/manguesechee-agent/src/file_clipboard.rs) parses its URIs and builds a list of relative paths, types, and sizes. Both sides must allow clipboard and file sharing. Every transfer, whichever side initiated the control connection and including `send-file`, uses a dedicated connection to the receiver's listening port with a 500 MiB default limit, so input is never delayed by file data. The receiver still accepts the inline transfers of older peers, up to 15 MiB.

The [transfer engine](../crates/manguesechee-agent/src/file_transfer.rs) sends an offer, chunks of up to 64 KiB, and a completion message. The receiver checks the entry count, total size, paths, and per-file offsets. It writes relative to a private staging directory without following symlinks.

After verifying all file sizes, the receiver publishes the completed selection to its desktop clipboard and sends `FileReceived`. The CLI waits for confirmation of the matching transfer and peer. The user still needs to paste the selection into a destination folder.

## Local IPC and desktop integration

The [IPC server](../crates/manguesechee-agent/src/ipc_server.rs) accepts newline-delimited JSON on a per-user Unix socket. The [shared IPC module](../crates/manguesechee-core/src/ipc.rs) defines `GuiCommand`, `AgentEvent`, and the runtime paths. Most commands return one event. A file send can return multiple transfer updates on the same connection.

| Location | Contents |
|---|---|
| `$XDG_RUNTIME_DIR/manguesechee/` | `agent.sock` for IPC and `agent.pid` for process checks. If `XDG_RUNTIME_DIR` is unset or empty, `/run/user/$UID` is used when it exists, otherwise `/tmp/manguesechee-$UID`. `agent.lock` keeps a single agent per directory. |
| `$XDG_CONFIG_HOME/manguesechee/` (normally `~/.config/manguesechee/`) | `config.toml`, `known_peers.json`, and the TLS identity under `tls/v2/`. |
| `$XDG_CACHE_HOME/manguesechee/staged/` (normally `~/.cache/manguesechee/staged/`) | Incoming and recently completed file selections. |

The [desktop app](../crates/manguesechee-ui/src/main.rs) polls agent status and updates the Slint views and [tray menu](../crates/manguesechee-ui/src/tray.rs). The tray uses `ksni` over D-Bus and requires a StatusNotifierItem host. The packaged [systemd user service](../dist/manguesechee-agent.service) starts the agent independently of the desktop launcher.
