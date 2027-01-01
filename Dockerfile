# syntax=docker/dockerfile:1

ARG SELKIES_BASE_IMAGE=ghcr.io/selkies-project/selkies/base:main-debiantrixie

FROM --platform=$BUILDPLATFORM node:26-trixie-slim AS attachment-source
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && \
    rm -rf /var/lib/apt/lists/*
COPY attachments/fetch.sh /integration/
RUN sh /integration/fetch.sh /build

FROM --platform=$BUILDPLATFORM rust:1-slim-trixie AS attachment-client-wasm
WORKDIR /build
COPY --from=attachment-source /build ./
RUN sh scripts/ci/build-wasm.sh /out/selkies_ui_wasm.wasm

FROM attachment-source AS attachment-client
COPY --from=attachment-client-wasm /out/selkies_ui_wasm.wasm /opt/selkies_ui_wasm.wasm
COPY attachments/ /integration/
RUN node /integration/integrate.mjs && \
    node --test /integration/client.test.mjs && \
    SELKIES_UI_WASM=/opt/selkies_ui_wasm.wasm sh scripts/ci/build-web.sh && \
    (cd web/selkies-web-core && npm run typecheck) && \
    tar -czf /client-source.tar.gz --exclude=node_modules --exclude=dist --exclude='*.tsbuildinfo' \
      web scripts/ci/build-web.sh scripts/ci/build-wasm.sh infra/packaging/rust.sh Cargo.toml Cargo.lock crates/selkies-ui crates/selkies-ui-wasm docs/assets/logo LICENSE

FROM --platform=$BUILDPLATFORM rust:1-slim-trixie AS supervisor-builder

ARG TARGETARCH

WORKDIR /build

RUN if [ "${TARGETARCH}" = "arm64" ] && [ "$(uname -m)" != "aarch64" ]; then \
      apt-get update && \
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        gcc-aarch64-linux-gnu \
        libc6-dev-arm64-cross && \
      rm -rf /var/lib/apt/lists/* && \
      rustup target add aarch64-unknown-linux-gnu; \
    fi

COPY crates/wechat-supervisor/Cargo.toml crates/wechat-supervisor/Cargo.lock ./
COPY crates/wechat-supervisor/src ./src

RUN if [ "${TARGETARCH}" = "arm64" ] && [ "$(uname -m)" != "aarch64" ]; then \
      CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
      CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
      AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
      cargo build --release --locked --target aarch64-unknown-linux-gnu && \
      cp target/aarch64-unknown-linux-gnu/release/wechat-supervisor /build/wechat-supervisor; \
    else \
      cargo build --release --locked && \
      cp target/release/wechat-supervisor /build/wechat-supervisor; \
    fi

FROM ${SELKIES_BASE_IMAGE}

ARG TARGETARCH
ARG INSTALL_WECHAT_AT_BUILD=false

LABEL org.opencontainers.image.title="WeChat Selkies Rev" \
      org.opencontainers.image.description="Clean-room WeChat-only Selkies 2.3 container with VA-API/NVENC defaults, optional native Pelorus API, and ToS-safe first-boot WeChat verification" \
      org.opencontainers.image.source="https://github.com/LetterXbox/wechat-selkies-rev" \
      org.opencontainers.image.licenses="MIT"

USER 0
SHELL ["/bin/sh", "-c"]
RUN selkies-privileged-files release

USER 1000
SHELL ["/usr/bin/fakeroot", "--", "/bin/sh", "-c"]
RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      libasound2t64 \
      libatk-bridge2.0-0t64 \
      libatk1.0-0t64 \
      libatomic1 \
      libcups2t64 \
      libnspr4 \
      libnss3 \
      libpangocairo-1.0-0 \
      libxcb-glx0 \
      libxcb-randr0 \
      libxcb-render0 \
      libxcb-shape0 \
      libxcb-shm0 \
      libxcb-sync1 \
      libxcb-util1 \
      libxcb-xfixes0 \
      libxcb-xkb1 \
      libxcomposite1 \
      libxdamage1 \
      libxi6 \
      libxkbcommon0 \
      libxrandr2 \
      libxrender1 \
      libxss1 \
      python3-dbus \
      python3-gi \
      python3-xlib \
      shared-mime-info \
      stalonetray && \
    sed -i 's/^# *zh_CN\.UTF-8 UTF-8/zh_CN.UTF-8 UTF-8/' /etc/locale.gen && \
    locale-gen && \
    apt-get autoclean && \
    rm -rf /var/lib/apt/lists/* /var/tmp/* /tmp/*

USER 0
SHELL ["/bin/sh", "-c"]
RUN selkies-privileged-files restore && \
    rm -f /usr/bin/sudo-root && \
    sed -i '/^ubuntu[[:space:]]/d' /etc/sudoers && \
    (gpasswd -d ubuntu sudo >/dev/null 2>&1 || true) && \
    chown -h 0:0 / /tmp && \
    chmod 0755 / && \
    chmod 1777 /tmp && \
    mkdir -p /config /etc/wechat-selkies /var/lib/wechat-selkies/staging /etc/xdg/openbox /etc/xdg/labwc && \
    find / -xdev -user 1000 -not -path '/config' -not -path '/config/*' -not -path '/etc/service' -not -path '/etc/service/*' -exec chown -h 0:0 {} + && \
    chmod 0700 /root && \
    chown -R 0:0 /etc/wechat-selkies /var/lib/wechat-selkies /etc/xdg/openbox /etc/xdg/labwc && \
    chmod 0755 /var/lib/wechat-selkies && \
    chmod 0700 /var/lib/wechat-selkies/staging && \
    chown -R 1000:1000 /etc/service && \
    chown 1000:1000 /config && \
    usermod -d /config ubuntu && \
    test -x /usr/local/libexec/selkies/Xvfb && \
    rm -f /usr/bin/Xvfb

COPY --chown=0:0 --from=supervisor-builder /build/wechat-supervisor /usr/local/bin/wechat-supervisor
COPY --chown=0:0 versions/wechat.json /etc/wechat-selkies/wechat.json
COPY --chown=0:0 --from=attachment-client /build/dist/web/ /usr/local/share/wechat-client/
COPY --chown=0:0 --from=attachment-client /client-source.tar.gz /usr/local/share/doc/wechat-client/
COPY --chown=0:0 --from=attachment-client /build/LICENSE /usr/local/share/doc/wechat-client/LICENSE
COPY --chown=0:0 root/ /

RUN chmod 0755 \
      /usr/bin/Xvfb \
      /usr/local/libexec \
      /usr/local/bin/wechat-supervisor \
      /usr/local/bin/wechat-entrypoint \
      /etc/xdg/openbox/autostart \
      /etc/xdg/labwc/autostart && \
    chmod 0644 \
      /usr/local/libexec/wechat_attachments.py \
      /etc/wechat-selkies/wechat.json \
      /etc/xdg/openbox/rc.xml \
      /etc/xdg/openbox/menu.xml \
      /etc/xdg/labwc/menu.xml && \
    xvfb_help="$(/usr/bin/Xvfb -help 2>&1 || true)" && \
    printf '%s\n' "${xvfb_help}" | grep -q -- '-glamor' && \
    printf '%s\n' "${xvfb_help}" | grep -q -- '-maxclients'

RUN if [ "${INSTALL_WECHAT_AT_BUILD}" = "true" ]; then \
      /usr/local/bin/wechat-supervisor bootstrap \
        --cache-dir /tmp/wechat-build-cache \
        --manifest /etc/wechat-selkies/wechat.json && \
      rm -rf /tmp/wechat-build-cache; \
    fi

ENV HOME="/config" \
    TITLE="WeChat" \
    TZ="Asia/Shanghai" \
    LANG="zh_CN.UTF-8" \
    LANGUAGE="zh_CN:zh" \
    LC_ALL="zh_CN.UTF-8" \
    QT_LINUX_ACCESSIBILITY_ALWAYS_ON="1" \
    SELKIES_WM="true" \
    SELKIES_DESKTOP="false" \
    SELKIES_SESSION_SWITCH="false" \
    SELKIES_WM_MAXIMIZE="false" \
    SELKIES_PELORUS="false" \
    SELKIES_COMMAND_ENABLED="false" \
    SELKIES_GAMEPAD_ENABLED="false|locked" \
    SELKIES_GAMEPAD_ON_START="false" \
    SELKIES_PRINTING_ENABLED="false" \
    SELKIES_UI_SIDEBAR_SHOW_GAMEPADS="false" \
    SELKIES_UI_SIDEBAR_SHOW_GAMING_MODE="false" \
    SELKIES_UI_SIDEBAR_SHOW_APPS="false" \
    SELKIES_PORT="" \
    SELKIES_HTTPS_PORT="" \
    SELKIES_ENABLE_HTTPS="false" \
    SELKIES_ENABLE_BASIC_AUTH="" \
    SELKIES_ENCODER="h264enc,vp9enc,h265enc,vp8enc" \
    SELKIES_RATE_CONTROL_MODE="crf,cbr" \
    SELKIES_VIDEO_CRF="25" \
    PIXELFLUX_WAYLAND="false" \
    DISABLE_DRI3="false" \
    AUTO_START_WECHAT="true" \
    WECHAT_WINDOW_AUTOFIT="true" \
    WECHAT_FILE_ATTACHMENTS="false" \
    WECHAT_SHOW_TRAY="true" \
    WECHAT_HEALTH_PORT="8090" \
    WECHAT_MANIFEST_PATH="/etc/wechat-selkies/wechat.json" \
    WECHAT_CACHE_DIR="/config/.wechat-cache" \
    WECHAT_PELORUS_ALLOW_UNAUTHENTICATED="false"

WORKDIR /config

HEALTHCHECK --interval=30s --timeout=5s --start-period=90s --retries=3 \
    CMD ["/usr/local/bin/wechat-supervisor", "healthcheck"]

EXPOSE 3000 3001
VOLUME /config
ENTRYPOINT ["/usr/local/bin/wechat-entrypoint"]
