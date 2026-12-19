# LinuxRDP

I wrote this because I hate all other RDP clients for Linux.

LinuxRDP is a fast, fullscreen-first Remote Desktop client built in Rust on top of [IronRDP](https://github.com/Devolutions/IronRDP) for **Linux (Wayland & X11)** and **macOS (Apple Silicon)**.

## Highlights

- **Fullscreen & multi-window across monitors** — Fullscreen covers the top bar and dock. Move the pointer to the top edge for the slide-down bar (tabs, pin, display, screen, pop-out, disconnect), open independent windows (`+Win` / `Ctrl+Alt+N`), pop live tabs out into their own window without disconnecting, move windows across monitors (`Screen` / `Ctrl+Alt+M`), and switch directly between fullscreen RDP windows with **`Right Ctrl + Tab`**.
- **Real keyboard capture** — While a session is focused, `Alt+Tab` and desktop shortcuts go straight to the remote machine. Tap **`Right Ctrl`** to release focus back to the host; click the remote desktop to resume. `Ctrl+Alt+Home` toggles the top bar; `Ctrl+Alt+End` sends `Ctrl+Alt+Del`.
- **Full bidirectional clipboard (text, images, files & folders)** — Copy and paste text, PNG images, individual files, and entire directory trees between your host OS and remote Windows desktops, and stream files directly peer-to-peer between two open RDP windows without intermediate disk copies.
- **Microsoft Entra ID (RDS AAD) & password auth** — Supports both standard CredSSP/NLA logins and Entra web sign-in (MFA) for Entra-joined Windows 11 PCs, with automatic handling of Entra P2P certificate rotation and TOFU certificate pinning.
- **Per-bookmark display controls** — 1080p / 2K / 4K presets or custom dimensions, match-window vs. fixed remote resolution, and letterbox vs. stretch scaling.
- **Saved bookmarks & native keyring** — Bookmarks live in `~/.local/share/linuxrdp/connections.json` (hosts, users, domains, display settings). Passwords stay in your OS keyring (GNOME Keyring on Linux, Keychain on macOS).

---

## Linux (Ubuntu / Wayland & X11)

**First-time install (installs system dependencies and Rust toolchain):**

```bash
chmod +x install.sh scripts/*.sh
./install.sh
```

**Code-only rebuild (no `sudo`):**

```bash
./scripts/remote-build.sh
```

**Push & build over SSH from another machine:**

Set `LINUXRDP_SSH=user@host` first, then run:

- Linux / macOS / WSL / Git Bash: `./scripts/push-laptop.sh`
- Windows PowerShell: `powershell -NoProfile -File scripts/install-laptop.ps1`

Launch from the app grid or run `~/.local/bin/linuxrdp`.

---

## macOS (Apple Silicon)

LinuxRDP also builds natively for **Apple Silicon (`aarch64-apple-darwin`)** as a `.app` bundle and standard macOS `.pkg` installer, including:

- Native macOS Keychain password storage
- Bidirectional `NSPasteboard` clipboard support (Finder files & folders, UTF-8 text, PNG/TIFF images)
- Entra ID browser sign-in via `http://localhost` loopback (optional custom `msauth://` scheme)
- H.264 / AVC444 graphics (`openh264`) and audio redirection

### Installing from the `.pkg`

1. Download `LinuxRDP-<version>-arm64.pkg` from the **Build macOS Apple Silicon Installer** GitHub Actions workflow artifact (or Releases).
2. Double-click the `.pkg` to install `/Applications/LinuxRDP.app`.
   - Because CI builds are ad-hoc signed rather than Apple Developer notarized, macOS Gatekeeper may ask you to confirm: right-click the `.pkg` → **Open** (or allow it in **System Settings → Privacy & Security → Open Anyway**).
3. Launch **LinuxRDP** from `/Applications`.

### Building the `.pkg` locally on a Mac

Requires macOS 12+ on Apple Silicon, Xcode Command Line Tools, and Rust 1.94+:

```bash
chmod +x scripts/macos-app.sh
./scripts/macos-app.sh
```

This produces `dist/LinuxRDP.app` and `dist/LinuxRDP-<version>-arm64.pkg`.

---

## License

MIT — see [LICENSE](LICENSE).
