# antiX (Sway) installation

This guide targets the verified host environment: Debian 13 Trixie, x86_64, glibc 2.41, runit, eudev, and Wayland/Sway. The paired client is Ubuntu 24.04.4, x86_64, glibc 2.39, systemd, and Xorg.

Both systems use the same x86_64 Linux binaries. The release bundle is built in Ubuntu 22.04 userspace and gated by a GLIBC 2.35 symbol-version check. It is not a static/musl build; runtime shared libraries are still required.

## 1. Install the shared binary bundle

Download `manguesechee-<version>-linux-x86_64-glibc2.35.tar.gz`, verify it with the release's `SHA256SUMS`, then extract it:

```sh
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf manguesechee-*-linux-x86_64-glibc2.35.tar.gz
cd manguesechee-*-linux-x86_64-glibc2.35
```

Install runtime libraries and Wayland clipboard tools if missing:

```sh
sudo apt update
sudo apt install --no-install-recommends libgcc-s1 libstdc++6 libfontconfig1 libxkbcommon0 libinput10 wl-clipboard
```

Install for the desktop account:

```sh
sudo ./install-antix.sh "$USER" host
```

The `host` role grants physical evdev access through the `input` group, but not `uinput` access. Choose `both` only if antiX will also receive/inject remote keyboard and mouse events:

```sh
sudo ./install-antix.sh "$USER" both
```

The script installs binaries and a dedicated eudev rule. It does not install Rust/Cargo, compile, open firewall ports, create a systemd unit, or alter runit services.

## 2. Input permissions

The agent uses libinput's udev backend on the desktop seat (normally `seat0`); eudev supplies device discovery and `libinput10` is required at runtime. Touchpads are detected automatically and need no per-device Sway setting. The rule is independent of logind ACLs:

- `/dev/input/event*`: `root:input`, mode `0660`
- `/dev/uinput`: `root:uinput`, mode `0660`

After signing out and back in, check:

```sh
id -nG
ls -l /dev/input/event*
test -r /dev/input/eventN
```

Replace `eventN` with the actual keyboard/mouse event node. If using `both`, check `ls -l /dev/uinput` and `test -w /dev/uinput` too. The installer creates missing groups; `both` additionally loads `uinput` and adds it to `/etc/modules-load.d/manguesechee.conf`.

Membership in `input` can expose physical keystrokes. Keep it limited to the trusted desktop account.

## 3. Start in Sway (no systemd)

The agent needs the live Wayland environment and clipboard socket. Do not start it as a root-level runit service before Sway creates `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`.

Add to `~/.config/sway/config`:

```sway
exec manguesechee-cli daemon start
```

Reload Sway or log in again. The CLI falls back to spawning the sibling agent directly when systemd is unavailable. Manage it from a terminal in the same Sway session:

```sh
manguesechee-cli daemon status
manguesechee-cli daemon restart
manguesechee-cli daemon stop
manguesechee-cli daemon start
```

Direct `daemon restart` works without systemd. `daemon enable/disable` remains systemd-specific; use the Sway `exec` line for login startup. The Sway-session startup is the supported antiX path. Do not install the agent as a system boot service: a boot-time process would lack the Wayland display and clipboard environment.

Optional screen-size detection uses `wlr-randr`. Otherwise set actual dimensions under `[screen]` in the config.

## 4. Configure antiX as controller

Keep `[input].enabled = true` on antiX. Merge these settings into the existing configuration, preserving the generated device identity and saved peers:

```toml
[network]
discovery = false
port = 24800

[input]
enabled = true

[clipboard]
enabled = true
files_enabled = true
```

Start with direct IP and discovery disabled. UDP 5353 can remain closed until mDNS is deliberately enabled.

## 5. Ubuntu 24.04 Xorg client

Install the matching DEB from the same release; this uses prebuilt binaries:

```sh
sudo apt install ./manguesechee_<version>_amd64.deb
sudo apt install --no-install-recommends xclip
```

Set `enabled = false` under `[input]` on Ubuntu (receive-only), while keeping clipboard and file sharing enabled:

```toml
[input]
enabled = false

[clipboard]
enabled = true
files_enabled = true
```

The existing DEB hook adds both `input` and `uinput` groups and grants active-session ACLs for input devices. For this receive-only client, the required setting is `[input].enabled = false`: the agent will not capture Ubuntu's physical keyboard/mouse for outgoing control. The package's udev/logind permissions may still make the device nodes accessible to the active desktop user; removing only the `input` group is not a complete ACL revocation. Keep `uinput` access so Ubuntu can inject received events. Run the UI/CLI as the desktop user, never with `sudo`.

Check Xorg environment variables:

```sh
echo "$XDG_SESSION_TYPE"
echo "$DISPLAY"
echo "$XAUTHORITY"
manguesechee-cli daemon status
```

The X11 clipboard backend uses `xclip` (and optionally `xsel`). The systemd user unit passes `DISPLAY` and `XAUTHORITY` from the session.

## 6. Network and TLS pairing

Each machine listens on TCP 24800. Both directions are required because file transfers open a separate connection to the receiver's listening port. Permit inbound TCP 24800 on both firewalls, restricted to the peer LAN IP where possible:

```sh
sudo ufw allow from <PEER_LAN_IP> to any port 24800 proto tcp
```

UDP 5353 is only needed for mDNS. On antiX, connect directly:

```sh
manguesechee-cli connect <UBUNTU_LAN_IP>:24800
```

On both computers, compare the six-digit pairing codes:

```sh
manguesechee-cli pairings
manguesechee-cli approve <LOCAL_REQUEST_ID>
```

Approve only matching codes and expected peers, within two minutes. TLS 1.3 is mandatory.

## 7. Switching and transfers

Place Ubuntu to the right:

```sh
manguesechee-cli layout set <UBUNTU_LAN_IP>:24800 right
```

Test `Ctrl+Alt+Right` first, then edge-gliding. `Ctrl+Alt+Escape` returns control to antiX. Test text clipboard both ways, then a small file and folder. The default file-selection limit is 500 MiB; both machines must accept TCP 24800.

## 8. Recovery and rollback

Keep SSH access to antiX tested and a physical keyboard available. Test `Ctrl+Alt+Escape` before relying on edge switching. From SSH, stop the agent:

```sh
pkill -TERM -u <ANTIX_USER> -x manguesechee-agent
```

Terminating the agent releases its evdev grabs. Do not rely solely on a Sway key binding as recovery.

To roll back antiX, stop the agent and remove the Sway `exec` line. Then run `sudo rm -f /usr/local/bin/manguesechee-agent /usr/local/bin/manguesechee-cli /usr/local/bin/manguesechee-ui /etc/udev/rules.d/70-manguesechee.rules` and reload udev rules with `sudo udevadm control --reload-rules`. Preserve `~/.config/manguesechee/` to retain the device identity and pairings. On Ubuntu, use `sudo apt remove manguesechee`; back up its config first if you need the TLS identity and saved trust records.
