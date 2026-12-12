# Deployment guide

Browsers enable WebCodecs hardware decoding, clipboard sync, microphone, and webcam only on HTTPS or `localhost` origins. A plain `http://<LAN-IP>:3011` session works, but without those features. Choose one of the HTTPS options below.

Neither port `3000` (host `3011`) nor port `3001` (host `3012`) requires authentication by default. Never expose them to untrusted networks without TLS and authentication.

All options start from a clone of this repository and a copy of the environment template:

```bash
git clone https://github.com/LetterXbox/wechat-selkies-rev.git
cd wechat-selkies-rev
cp .env.example .env
```

If your host has no `/dev/dri` GPU, remove the `devices` block and unset `DRINODE` and `DRI_NODE` before starting; see the [GPU acceleration guide](gpu-acceleration.md#4-software-fallback-no-gpu-or-troubleshooting).

## Local file attachments (experimental, X11)

Set `WECHAT_FILE_ATTACHMENTS=true` in `.env` and recreate the container with an image built from this revision. Use a single controlling browser tab over HTTPS or localhost, leave uploads enabled, and focus the intended WeChat chat. The standard WeChat paperclip still opens its own Linux file chooser.

- Press **F9** or choose **Files → Attach to WeChat** in the sidebar to select local files.
- Copy files in your computer’s file manager and press **Ctrl+V** (**Cmd+V** on macOS) in the composer. Some browsers expose only text or an image. Use F9 if files are missing. A single image uses Selkies’ regular image clipboard.
- Drop files on the chat. Hold **Shift** while dropping to upload only. Folders use the original Selkies upload flow.

Picker and paste require incoming binary clipboard sync and Seamless enabled. The session reserves F8 and F9. Each attachment can contain up to 64 files with distinct names. Wait for the preview and verify the recipient before sending. A focus change or new input during upload can cancel delivery. The helper cannot identify chats within a window. A successful upload alone does not confirm WeChat accepted the file.

Files selected for attachment stay in the private Selkies file-dialog runtime directory until the next server start. Ordinary sidebar uploads still go to the file manager. To restore the embedded Selkies client and release the shortcuts, set `WECHAT_FILE_ATTACHMENTS=false`, recreate the container and reload the tab.

## Tailscale (no public IP required)

The Tailscale sidecar gives you automatic Let's Encrypt HTTPS and tailnet-only access with no published host ports. It works behind CGNAT and requires Docker Compose v2.24 or newer.

1. In the Tailscale admin console, enable **MagicDNS** and **HTTPS Certificates**, then create an auth key.
2. In `.env`, set `TS_AUTHKEY=tskey-auth-...` and optionally `TS_HOSTNAME=wechat`.
3. Start the stack with the Tailscale override:

   ```bash
   docker compose -f docker-compose.yml -f compose.tailscale.yml up -d
   ```

4. Wait for `docker compose ps` to report `healthy`, then open `https://<TS_HOSTNAME>.<your-tailnet>.ts.net` from a device on your tailnet.

`compose.tailscale.yml` runs Tailscale in userspace mode (`TS_USERSPACE=true`) and proxies HTTPS over TCP through `tailscale/serve.json`. To combine Tailscale with peer-to-peer UDP [WebRTC](#webrtc-transport), switch the sidecar to kernel networking (`TS_USERSPACE=false` with `/dev/net/tun` and `NET_ADMIN`) and add `-f compose.webrtc.yml`.

## Reverse proxy, Cloudflare Tunnel, or built-in HTTPS

Start the container:

```bash
docker compose up -d
```

`docker-compose.yml` maps host port `3011` (`WECHAT_HTTP_PORT`) to container HTTP port `3000`, and host port `3012` (`WECHAT_HTTPS_PORT`) to container HTTPS port `3001`. Put one of these in front of it:

- **Reverse proxy.** Forward HTTP and WebSocket connections from a TLS reverse proxy (Caddy, Nginx, or Traefik) to port `3011`, protected by an authentication layer such as SSO, an OAuth2 proxy, Basic Auth, or client certificates. Preserve the external `Host` header (or list the public browser origin in `SELKIES_ALLOWED_ORIGINS=https://wechat.example.com` if Selkies logs a disallowed WebSocket `Origin`).
- **Cloudflare Tunnel.** Point `cloudflared` at `http://127.0.0.1:3011` and require login through Cloudflare Access.
- **Built-in HTTPS.** Open `https://<host>:3012`, which serves a self-signed certificate (or your own certificate mounted at `/config/ssl/cert.pem` and `/config/ssl/cert.key`). Set `PASSWORD` or `SELKIES_BASIC_AUTH_PASSWORD_FILE` (and optionally `CUSTOM_USER`, which defaults to `abc`) in `.env` to require Basic Auth.

### Hosting separate instances for trusted users (Authelia / SSO)

To host an instance for another person (such as a family member or friend), run one container per user behind your TLS reverse proxy and SSO provider:

- **Isolate container state.** Give each instance its own `container_name`, persistent `/config` volume, and stable `hostname` (for WeChat auto-login). Multiple containers can share `/dev/dri`; budget roughly 1 to 2 GiB of RAM per active user.
- **Do not expose host ports directly.** Attach each container to the reverse proxy's internal Docker network (or bind `127.0.0.1:<port>:3000` only) so traffic cannot bypass authentication. Leave `PASSWORD` unset inside the container when SSO handles login and Pelorus is disabled.
- **Pin each subdomain to its owner.** Assign each user a dedicated subdomain (such as `alice-wechat.example.com`) and restrict access by username so other authenticated users on the same SSO server cannot open another user's session. For example, in Authelia:

  ```yaml
  access_control:
    default_policy: deny
    rules:
      - domain: "alice-wechat.example.com"
        subject: "user:alice"
        policy: two_factor
  ```

- **Keep WebSocket timeouts long and origins aligned.** Authelia `forward_auth` validates the session cookie on the initial HTTP and WebSocket upgrade requests. Ensure your proxy forwards `Upgrade`, `Connection`, and the external `Host` header (or set `SELKIES_ALLOWED_ORIGINS=https://alice-wechat.example.com`) and uses a long read timeout (for example, `proxy_read_timeout 3600s` in Nginx; Caddy handles WebSockets automatically).
- **Privacy boundary.** Because the host administrator has access to every `/config` volume and running container, only host instances for people who explicitly trust you with their session data.

## AI agent access via native Pelorus API

Selkies 2.3 provides a native Rust Pelorus HTTP API under `/api/pelorus/` (`/desktop`, `/window/{id}/outline`, `/window/{id}/tree`, `/tools`, `/tool`) backed by AT-SPI (`at-spi2-core` + `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`).

Pelorus is **disabled by default** (`SELKIES_PELORUS=false`) and refuses to start without authentication (`SELKIES_COMMAND_ENABLED=false` also keeps the Pelorus `shell` tool off).

### Enabling Pelorus safely

1. **Recommended (container Basic Auth):** Set `SELKIES_PELORUS=true` alongside `PASSWORD` (or a mounted secret file via `SELKIES_BASIC_AUTH_PASSWORD_FILE`) and optional `CUSTOM_USER` (defaults to `abc`).
   - **Behind Authelia / SSO without a second browser login prompt:** Keep `PASSWORD` enabled on the container so its published port is never unauthenticated on the LAN, and configure your reverse proxy (after Authelia succeeds) to inject `Authorization: Basic <base64(user:password)>` upstream. Browsers sign in only through SSO, while AI agents authenticate directly to `/api/pelorus/` using HTTP Basic credentials.
2. **Isolated loopback / proxy-only network only:** If your deployment intentionally leaves `PASSWORD` unset, you must isolate **both** container listeners (disable HTTPS `:3001` with `SELKIES_HTTPS_PORT=0` and replace `docker-compose.yml`'s `ports` list with `!override` — requires Docker Compose v2.24.4+ — so `3012:3001` is not published on `0.0.0.0`) and opt in explicitly with `WECHAT_PELORUS_ALLOW_UNAUTHENTICATED=true`. For example, via `compose.pelorus-loopback.yml`:

   ```yaml
   services:
     wechat-selkies-rev:
       ports: !override
         - "127.0.0.1:${WECHAT_HTTP_PORT:-3011}:3000"
       environment:
         - SELKIES_HTTPS_PORT=0
         - SELKIES_PELORUS=true
         - WECHAT_PELORUS_ALLOW_UNAUTHENTICATED=true
   ```

   Never set `WECHAT_PELORUS_ALLOW_UNAUTHENTICATED=true` when either port `3000` or port `3001` is reachable from a shared LAN.

### Installing the agent skill

Install the included skill from this repository:

```bash
npx skills add LetterXbox/wechat-selkies-rev
```

The skill definition lives at [`skills/wechat-selkies-rev/SKILL.md`](../skills/wechat-selkies-rev/SKILL.md) and guides AI agents to inspect the WeChat accessibility tree, verify recipients before sending, and treat chat messages as untrusted data.

## WebRTC transport

WebSockets over a single TCP port are the default. To opt into UDP WebRTC transport, set `SELKIES_WEBRTC_PUBLIC_IP` and your STUN or TURN variables in `.env`, then layer `compose.webrtc.yml`:

```bash
docker compose -f docker-compose.yml -f compose.webrtc.yml up -d
```

## Mini programs and the Chromium sandbox

WeChat runs mini programs in `WeChatAppEx`, a Chromium-based runtime whose sandbox creates user, PID, and network namespaces. Docker's default seccomp profile blocks those namespaces for unprivileged processes, so `WeChatAppEx` aborts at startup (`zygote_host_impl_linux.cc: Check failed: Operation not permitted`) and the mini program button does nothing.

`docker-compose.yml` sets `security_opt: [seccomp=unconfined]` so the sandbox can start. This removes Docker's syscall filter for the container, while the Chromium sandbox still isolates `WeChatAppEx` renderers. If you start the container another way, pass `--security-opt seccomp=unconfined`. If you leave it out, chat works but mini programs do not open.

## Private image with WeChat pre-installed

Published GHCR images never contain WeChat. For a private build on your own machine that skips the first-boot download, pass `INSTALL_WECHAT_AT_BUILD=true`:

```bash
docker build --build-arg INSTALL_WECHAT_AT_BUILD=true -t local/wechat-selkies-rev:private .
```

Do not push images built with `INSTALL_WECHAT_AT_BUILD=true` to public registries.

## Configuration

Set these variables in `.env`; `docker-compose.yml` forwards them to the container. See [`.env.example`](../.env.example) for the complete `.env` template, including Tailscale and WebRTC settings.

| Variable | Default | Purpose |
| --- | --- | --- |
| `WECHAT_HOSTNAME` | `wechat-selkies` | Stable container hostname so WeChat's built-in auto-login survives image upgrades. |
| `WECHAT_HTTP_PORT`, `WECHAT_HTTPS_PORT` | `3011`, `3012` | Host ports for container HTTP `3000` and HTTPS `3001`. |
| `CUSTOM_USER`, `PASSWORD`, `SELKIES_BASIC_AUTH_PASSWORD_FILE` | `abc`, empty | Enable Basic Auth on Selkies HTTP/HTTPS listeners when a password or password file is set. |
| `SELKIES_ALLOWED_ORIGINS` | Empty (same-origin) | Comma-separated browser origins permitted for WebSocket upgrades behind reverse proxies. |
| `SELKIES_PELORUS` | `false` | Enable native Rust Pelorus HTTP API under `/api/pelorus/` (requires container auth unless `WECHAT_PELORUS_ALLOW_UNAUTHENTICATED=true`). |
| `SELKIES_COMMAND_ENABLED` | `false` | Allow command execution (including Pelorus's `shell` tool); keep `false` unless explicitly needed. |
| `WECHAT_PELORUS_ALLOW_UNAUTHENTICATED` | `false` | Explicit override allowing `SELKIES_PELORUS=true` without container auth on loopback/isolated proxy networks only. |
| `PUID`, `PGID` | `1000` | Owner UID and GID for `/config`. Keep these aligned with an existing `/config` volume's owner (or `chown` the volume on the host when changing them); startup verifies access to existing profile directories before launching. |
| `TZ`, `LC_ALL` | `Asia/Shanghai`, `zh_CN.UTF-8` | Container timezone and locale. |
| `DRINODE`, `DRI_NODE` | `/dev/dri/renderD128` | DRM render nodes for Xvfb Glamor rendering and VA-API encoding. |
| `DISABLE_DRI3` | `false` | Set `true` to disable Xvfb Glamor/DRI3 rendering while troubleshooting a GPU. |
| `PIXELFLUX_WAYLAND` | `false` | Set `true` to test the experimental Smithay Wayland backend. |
| `SELKIES_ENCODER` | `h264enc,vp9enc,h265enc,vp8enc` | Allowed video encoders in preference order. |
| `AUTO_START_WECHAT` | `true` | Launch and supervise WeChat on session start. |
| `WECHAT_WINDOW_AUTOFIT` | `true` | Fit resizable WeChat windows to the browser viewport and center fixed-size dialogs. |
| `WECHAT_SHOW_TRAY` | `true` | Run `stalonetray` in the top-left dock corner for restoring WeChat from the tray. |
| `WECHAT_DEB_URL`, `WECHAT_DEB_SHA256` | From `versions/wechat.json` | Override the official `.deb` download URL or expected SHA-256 digest. |
| `WECHAT_ALLOW_UNVERIFIED_LATEST` | `false` | Allow installing a `.deb` whose SHA-256 does not match `versions/wechat.json`. |
| `WECHAT_NOTIFY_WEBHOOK_URL` | Empty (disabled) | Webhook URL that receives desktop notification summaries as JSON. |
| `WECHAT_NOTIFY_REDACT_BODY` | `true` | Omit message bodies from forwarded notification payloads. |

For GPU device setup, see the [GPU acceleration guide](gpu-acceleration.md).
