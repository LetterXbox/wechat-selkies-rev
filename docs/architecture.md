# Architecture

## 1. Base Image Selection

Evaluated against live GHCR manifests and upstream source:

| Dimension | `ghcr.io/selkies-project/selkies/base:main-debiantrixie` | `ghcr.io/selkies-project/selkies/base:main-ubuntu26.04` | Legacy `ghcr.io/linuxserver/baseimage-selkies:debiantrixie` |
| --- | --- | --- | --- |
| Compressed amd64 size | **~659 MB** (21 layers) | ~615 MB (22 layers) | ~867 MB (14 layers) |
| Architectures | `amd64`, `arm64` | `amd64`, `arm64` | `amd64`, `arm64` |
| Selkies stack | **2.3.0-dev** Rust server (`selkies-wm` + native Pelorus) | **2.3.0-dev** Rust server | 2.2.1 (Python/legacy Pelorus incompatible with native `/api/pelorus/`) |
| Rust builder ABI match | Exact match (`rust:1-slim-trixie`) | Different distro/glibc | Exact match (`rust:1-slim-trixie`) |
| Window manager | Built-in `selkies-wm` (Openbox `rc.xml`/`menu.xml` compatible) | Same | Standalone Openbox / `labwc` |
| HTTP/HTTPS ports | Dual-port native Rust server (`:3000` HTTP + `:3001` HTTPS) | Same | Nginx reverse proxy (`:3000` / `:3001`) |
| User & `/dev/dri` | `ubuntu` (UID 1000); wrapped by `wechat-entrypoint` for `PUID`/`PGID` and `/dev/dri` GID matching | Same | `s6-overlay` + `init-video` |

**Decision:** Build on **`ghcr.io/selkies-project/selkies/base:main-debiantrixie`** (resolved to a single digest per CI workflow run in `.github/workflows/build-publish.yml` so `amd64`/`arm64` stay identical without breaking when GHCR prunes old rolling `main` manifests; to be pinned to `2.3.0-debiantrixie@sha256:...` once Selkies tags `2.3.0`).

- Keeps exact Debian Trixie glibc compatibility with our `rust:1-slim-trixie` supervisor build stage and Debian package names (`libasound2t64`, `libcups2t64`, `libatk1.0-0t64`, `libatk-bridge2.0-0t64`).
- Eliminates LinuxServer's nginx proxy layer, DinD plumbing, and legacy Python Pelorus while keeping `/config`, `PUID`/`PGID`, automatic `/dev/dri` render-node GID matching, and ports `:3000` (HTTP) / `:3001` (HTTPS) drop-in compatible via `/usr/local/bin/wechat-entrypoint`.
- Enables Selkies's native Rust Pelorus HTTP API (`/api/pelorus/*`) over AT-SPI (`at-spi2-core`, `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`) while keeping Pelorus **off and fail-closed by default**.

## 2. Display Backend & Window Manager (`selkies-wm`)

- **Default: X11 + DRI3 (`PIXELFLUX_WAYLAND=false`, `DISABLE_DRI3=false`) with built-in `selkies-wm` (`SELKIES_WM=true`, `SELKIES_DESKTOP=false`, `SELKIES_SESSION_SWITCH=false`, `SELKIES_WM_MAXIMIZE=false`).**
  - Uses XLibre `Xvfb -glamor -dri` (configured via `selkies gpu-probe` and `DRINODE`, launched through `/usr/bin/Xvfb` with `-maxclients 1024` as burst headroom while preserving `/usr/local/libexec/selkies/Xvfb` as `/proc/self/exe`) for GPU-accelerated rendering and Intel/AMD VA-API (or NVIDIA NVENC) via `DRI_NODE` for H.264/VP9 hardware encoding.
  - Native Pelorus requires `SELKIES_WM=true` so the server has exact window IDs and geometry (`desktop_view`). Keeping `SELKIES_DESKTOP=false` and `SELKIES_SESSION_SWITCH=false` keeps the container strictly WeChat-only without panels or file managers.
  - `selkies-wm` natively parses Openbox-format `/etc/xdg/openbox/rc.xml` and `/etc/xdg/openbox/menu.xml`, runs `/etc/xdg/openbox/autostart`, and implements EWMH (`_NET_CLIENT_LIST`, `_NET_MOVERESIZE_WINDOW`, `_NET_ACTIVE_WINDOW`, `_NET_WM_STATE`) so `wechat-supervisor` keeps an uncapped resizable main WeChat window maximized (preventing `selkies-wm`'s unmaximized borderless fullscreen heuristic from stacking it above non-focused utility popups), centers fixed-size dialogs, and — gated specifically on `selkies-wm` — restores Qt XCB's `WM_NORMAL_HINTS` `USPosition`/`PPosition` coordinates for WeChat utility popups (such as emoji suggestions and the sticker picker) when `selkies-wm` places them at the workarea origin.
  - `/etc/xdg/openbox/rc.xml` includes `<application class="wechat" type="utility" title="wechat"><focus>no</focus><maximized>no</maximized></application>` before the general WeChat rule so WeChat's search-suggestion popup does not steal keyboard focus from the main search box. Existing `/config/.config/openbox/rc.xml` profiles are migrated automatically at startup.
- **Opt-in experimental Wayland (`PIXELFLUX_WAYLAND=true`):**
  - Runs Selkies's Smithay headless Wayland compositor with `selkies-wm` and `/etc/xdg/labwc/autostart` (`QT_QPA_PLATFORM=xcb` over XWayland). Kept opt-in until WeChat native Wayland input matches X11 stability.

## 3. Video Codecs, Transport & Auth

- **Encoder defaults:** `SELKIES_ENCODER="h264enc,vp9enc,h265enc,vp8enc"`, `SELKIES_RATE_CONTROL_MODE="crf,cbr"`, `SELKIES_VIDEO_CRF="25"`. Omitting `jpeg` prevents silent fallback to CPU-striped JPEG; hardware VA-API/NVENC encodes H.264/VP9 and clients decode via WebCodecs. See [`gpu-acceleration.md`](gpu-acceleration.md).
- **Dual-port WebSocket default:** Selkies's Rust server listens directly on HTTP `:3000` (`SELKIES_PORT=3000`, `SELKIES_ENABLE_HTTPS=false`) and self-signed HTTPS `:3001` (`SELKIES_HTTPS_PORT=3001`), preserving reverse-proxy, Tailscale, and direct HTTPS deployments with zero nginx overhead.
- **Origin guard:** Selkies 2.3 enforces same-origin WebSocket upgrade and cross-site Pelorus write checks; reverse proxies that rewrite `Host` or serve cross-origin embeds configure `SELKIES_ALLOWED_ORIGINS`.
- **Safe-by-default authentication & Pelorus:**
  - `wechat-entrypoint` strips the base image's placeholder `PASSWD=mypasswd`.
  - Basic Auth is enabled automatically whenever `PASSWORD`, `SELKIES_BASIC_AUTH_PASSWORD`, `SELKIES_BASIC_AUTH_PASSWORD_FILE`, or `FILE__PASSWORD` is configured (`CUSTOM_USER` defaults to `abc`), and disabled when unset (for SSO / Tailscale setups).
  - `SELKIES_PELORUS` and `SELKIES_COMMAND_ENABLED` default to `false`. Enabling `SELKIES_PELORUS=true` without container authentication (`PASSWORD` / `SELKIES_BASIC_AUTH_PASSWORD_FILE` / `SELKIES_MASTER_TOKEN`) fails closed at startup unless `WECHAT_PELORUS_ALLOW_UNAUTHENTICATED=true` is explicitly set for loopback or isolated proxy-network deployments.
- **Opt-in WebRTC:** Enabled via `compose.webrtc.yml` (`SELKIES_MODE=webrtc`, `SELKIES_ENABLE_DUAL_MODE=true`) with external STUN/TURN or `SELKIES_WEBRTC_PUBLIC_IP`.

## 4. ToS-Safe First-Boot Bootstrap & Rust Supervisor

`crates/wechat-supervisor` compiles to one lean synchronous Rust binary (`ureq` with `rustls`, `sha2`, `x11rb`, `clap`, `libc`; no Tokio runtime):

1. **`/usr/local/bin/wechat-entrypoint` (root wrapper before `setpriv` -> `/etc/container-entrypoint.sh`):**
   - Validates auth and Pelorus safety gates, maps `PUID`/`PGID` onto the `ubuntu` session user (`HOME=/config`), and appends supplemental GIDs for `/dev/dri/card*` and `/dev/dri/renderD*`.
   - Runs `wechat-supervisor bootstrap` as root:
     - Persists a stable `/etc/machine-id` in `/config/.wechat-cache/machine-id`.
     - Reads `/etc/wechat-selkies/wechat.json` (or `WECHAT_DEB_URL` / `WECHAT_DEB_SHA256` overrides), verifies/downloads the official `.deb` from `dldir1v6.qq.com` with strict SHA-256 verification (fail-closed unless `WECHAT_ALLOW_UNVERIFIED_LATEST=true`), and runs `dpkg -i` only when needed.
     - Points `SELKIES_UI_ICON` at the installed runtime WeChat icon so zero Tencent artwork is baked into the published image.
   - Migrates legacy `/config/.config/openbox/{rc.xml,autostart,menu.xml}`, ensures `$XDG_RUNTIME_DIR` permissions, drops privileges with `setpriv`, and hands off to `/etc/container-entrypoint.sh` (`s6-svscan /etc/service`).
2. **`wechat-supervisor run` (session user, launched from `/etc/xdg/openbox/autostart`):**
   - Calls `prctl(PR_SET_CHILD_SUBREAPER, 1)` and spawns `/usr/bin/wechat` in its own process group (`setsid`), reaping `WeChatAppEx` helpers cleanly on restart or shutdown.
   - Watches X11 RandR + `_NET_CLIENT_LIST` via `x11rb` to fit resizable main WeChat windows to the browser viewport and center fixed-size dialogs (never sends synthetic clicks or keystrokes), and monitors X11 client slots via `X-Resource` to reap disconnected `RetainTemporary` client slots (`KillClient(AllTemporary)`) leaked by upstream Selkies's `seat_desktop_windows_blocking` helper.
   - Serves `127.0.0.1:${WECHAT_HEALTH_PORT}/healthz` and `/readyz` for Docker `HEALTHCHECK` (`wechat-supervisor healthcheck`), verifying both WeChat process health and that the X11 server accepts a fresh bounded client connection (default `DestroyAll` close-down mode, zero leaked slots).
   - Optionally runs a session D-Bus `org.freedesktop.Notifications` webhook bridge when `WECHAT_NOTIFY_WEBHOOK_URL` is configured (`WECHAT_NOTIFY_REDACT_BODY=true` by default).

## 5. CI/CD & Upstream Tracking

- **`.github/workflows/build-publish.yml`:** Runs `cargo fmt --check`, `cargo clippy -- -D warnings`, and `cargo test`; resolves `ghcr.io/selkies-project/selkies/base:main-debiantrixie` to one digest per workflow run; builds `amd64` and verifies zero Tencent binaries/icons plus the Pelorus fail-closed gate; pushes multi-arch (`linux/amd64`, `linux/arm64`) images to GHCR on `main` and version tags.
- **`.github/workflows/track-wechat.yml`:** Runs daily (and on manual dispatch), executes `scripts/check-upstream-wechat.py` against Tencent's official URLs, and opens a pull request updating `versions/wechat.json` whenever upstream ships a new version or SHA-256.

## Browser attachments

The opt-in X11 path uses a checksum-pinned Selkies web client with the base image’s server. WeChat’s bundled Qt chooser does not currently request the desktop portal. A user gesture in the browser instead starts a portal request through an unprivileged X11 selection source. Selkies owns access checks, private per-request storage, upload progress and cleanup. The browser forwards the paste chord only after the source confirms clipboard ownership for that dialog ID. A drop uses XDND at the stream’s mapped pointer position. The source never types, clicks or submits a message.

The client build fails if an integration point changes. When updating the client pin, verify the portal request shape, runtime directory, transport input mapping and clipboard ordering against the server in the base image. The modified Selkies client remains under MPL 2.0. Its source and license ship under `/usr/local/share/doc/wechat-client/` in the image.
