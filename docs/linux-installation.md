# Linux installation

Manguesechee supports Linux desktop sessions using Wayland or X11. There are two installation paths: a prebuilt Linux archive, or a native DEB/RPM package built from source.

## Prebuilt Linux archive

The release archive currently targets x86_64 systems with glibc 2.35 or newer. It is dynamically linked, not a static or musl build. Required runtime libraries include libinput, libudev, Fontconfig, and xkbcommon. Install those libraries and the appropriate clipboard helper for your session before installing:

- Wayland clipboard integration: `wl-clipboard`.
- X11 clipboard integration: `xclip` (and optionally `xsel`).

Download the archive and checksum file from the [latest GitHub Release](https://github.com/reboost/mangue_sechee/releases/latest), verify it, and extract it:

```sh
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf manguesechee-*-linux-x86_64-glibc2.35.tar.gz
cd manguesechee-*-linux-x86_64-glibc2.35
```

The prebuilt installer checks the architecture, glibc baseline, runtime library resolution, bundle contents, desktop account, and requested permissions before installing. It deliberately does not choose an account or grant broad input access on your behalf. Supply both required options explicitly:

```sh
sudo ./install-prebuilt.sh --user "$USER" --access capture
```

The `--user` value must be an existing non-root desktop account. The `--access` value is required:

| Access mode | Permission | Use |
|---|---|---|
| `capture` | Adds the account to `input`. | This machine captures its physical keyboard and pointer. |
| `inject` | Adds the account to `uinput` and enables the kernel module. | This machine receives and injects remote input. |
| `both` | Adds the account to both groups. | This machine can capture and receive input. |

For example, a receive-only peer uses:

```sh
sudo ./install-prebuilt.sh --user "$USER" --access inject
```

The installer fails before changing the system when either required option is missing or invalid. It does not prompt interactively or infer the access role. This is intentional: input capture exposes physical keystrokes, and virtual-device access should be granted only when needed.

The installer places binaries under `/usr/local/bin` by default, installs a udev rule under `/etc/udev/rules.d`, and configures group-based access without relying on logind ACLs. Override the binary prefix with `--prefix /absolute/path`. Group membership changes take effect after signing out and back in.

## Start the agent in the graphical session

The agent must inherit the desktop user's live session environment, including `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY` or `DISPLAY`, and the applicable clipboard socket. Do not start it as root or as a system boot service.

From a terminal opened in the target desktop session, run:

```sh
manguesechee-cli daemon start
manguesechee-cli daemon status
```

To start it automatically, configure the desktop environment or compositor's session-autostart mechanism to run `manguesechee-cli daemon start` as the same desktop user. Autostart configuration is session-specific; there is no single compositor-independent Wayland startup file.

The direct process fallback in the CLI allows `start`, `stop`, `status`, and `restart` to work when a systemd user service is not available. The prebuilt installer does not create or enable a system service.

## Native DEB/RPM package built from source

On supported systemd-based installations, the repository provides a native package path:

```sh
sudo ./dist/install-from-source.sh
```

This installer builds the application locally and installs a DEB through APT or an RPM through DNF. It requires Rust 1.92 or newer, Cargo, a C toolchain, the development libraries, a known non-root invoking desktop account, and systemd tooling. Use `--deb` or `--rpm` to choose the package format explicitly.

Native packages install the systemd user unit and package hooks for device permissions, desktop integration, and upgrades. They are a separate installation method from the prebuilt archive; do not run both installers over the same installation unless you intend to switch methods.

## Upgrading a prebuilt installation

Download and verify the new release archive, extract it, then rerun `install-prebuilt.sh` with the same `--user` and `--access` options. The installer replaces the binaries and udev rule; it does not replace the user's configuration, peer pairings, or saved topology.

## Recovery and removal

Stop the agent from the same desktop session:

```sh
manguesechee-cli daemon stop
```

To remove a prebuilt installation, remove the installed binaries and udev rule, and remove the `uinput` module-load file only if no other application on the system needs it:

```sh
sudo rm -f /usr/local/bin/manguesechee-agent /usr/local/bin/manguesechee-cli /usr/local/bin/manguesechee-ui
sudo rm -f /etc/udev/rules.d/70-manguesechee-input.rules
sudo udevadm control --reload-rules
```

Remove the account from the `input` or `uinput` group only when it no longer needs access for any other application. Preserve `~/.config/manguesechee/` to retain the device identity, peer trust records, and saved layout.
