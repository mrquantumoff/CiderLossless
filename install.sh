#!/usr/bin/env bash
# CiderLossless installer.
#
#   curl -fsSL https://raw.githubusercontent.com/mrquantumoff/CiderLossless/main/install.sh | bash
#
# While the repository is private, pass a GitHub token (any token that can read the repo):
#
#   curl -fsSL -H "Authorization: Bearer $(gh auth token)" \
#     https://raw.githubusercontent.com/mrquantumoff/CiderLossless/main/install.sh \
#     | GITHUB_TOKEN="$(gh auth token)" bash
#
# Options (pass after `bash -s --` when piping):
#   --version TAG     install a specific release (default: latest)
#   --install-deps    install libvlc/libcurl/openssl with the system package manager (sudo)
#   --skip-fairplay   do not download Apple's FairPlay libraries now
#   --no-service      do not install the systemd user service
#   --no-plugin       do not install the Cider plugin
#   --force           reinstall even if the installed version is already the latest
#   --uninstall       remove everything this script installed (keeps the FairPlay session)
#
# Running it again updates an existing install (engine, plugin and service) in place;
# your Apple ID session, settings and cache are kept.
#
# Installs, all per-user:
#   ~/.local/share/cider-lossless/engine/          engine bundle
#   ~/.local/bin/cider-lossless-engine             symlink to the engine
#   ~/.config/cider-lossless/drm/rootfs/...        Apple's FairPlay libraries (fetched)
#   ~/.config/systemd/user/cider-lossless-engine.service
#   <Cider config>/plugins/dev.ciderlossless.plugin/

set -euo pipefail

REPO="mrquantumoff/CiderLossless"
PLUGIN_ID="dev.ciderlossless.plugin"
SERVICE="cider-lossless-engine.service"

DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
INSTALL_DIR="$DATA_HOME/cider-lossless/engine"
BIN_DIR="$HOME/.local/bin"
UNIT_DIR="$CONFIG_HOME/systemd/user"

VERSION=latest
INSTALL_DEPS=0
SKIP_FAIRPLAY=0
NO_SERVICE=0
NO_PLUGIN=0
UNINSTALL=0
FORCE=0

while [ $# -gt 0 ]; do
    case "$1" in
        --version) VERSION="$2"; shift 2 ;;
        --install-deps) INSTALL_DEPS=1; shift ;;
        --skip-fairplay) SKIP_FAIRPLAY=1; shift ;;
        --no-service) NO_SERVICE=1; shift ;;
        --no-plugin) NO_PLUGIN=1; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        --force) FORCE=1; shift ;;
        -h|--help) sed -n '2,30p' "$0" 2>/dev/null | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    esac
done

if [ -t 1 ]; then B=$'\e[1m'; G=$'\e[32m'; Y=$'\e[33m'; R=$'\e[31m'; N=$'\e[0m'; else B=''; G=''; Y=''; R=''; N=''; fi
step() { printf '%s==>%s %s\n' "$B$G" "$N" "$*"; }
warn() { printf '%swarning:%s %s\n' "$B$Y" "$N" "$*" >&2; }
die()  { printf '%serror:%s %s\n' "$B$R" "$N" "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

# Cider's plugin directories: native install first, then Flatpak. Cider 4.1 keeps its data in
# "cider"; 4.0 used "sh.cider.genten".
cider_plugin_dirs() {
    local d
    for d in "$CONFIG_HOME/cider" "$CONFIG_HOME/sh.cider.genten" \
        "$HOME/.var/app/sh.cider.genten/config/cider" "$HOME/.var/app/sh.cider.genten/config/sh.cider.genten"; do
        if [ -d "$d" ]; then echo "$d/plugins"; fi
    done
}

systemd_user_ok() { have systemctl && systemctl --user show-environment >/dev/null 2>&1; }

uninstall() {
    step "Uninstalling CiderLossless"
    if systemd_user_ok && [ -f "$UNIT_DIR/$SERVICE" ]; then
        systemctl --user disable --now "$SERVICE" >/dev/null 2>&1 || true
        rm -f "$UNIT_DIR/$SERVICE"
        systemctl --user daemon-reload
    fi
    rm -f "$BIN_DIR/cider-lossless-engine"
    rm -rf "$DATA_HOME/cider-lossless"
    local d
    while read -r d; do [ -n "$d" ] && rm -rf "${d:?}/$PLUGIN_ID"; done < <(cider_plugin_dirs)
    echo "Removed. Your FairPlay session and libraries remain in $CONFIG_HOME/cider-lossless;"
    echo "delete that directory to sign out completely."
}

if [ "$UNINSTALL" = 1 ]; then uninstall; exit 0; fi

# ── Platform and dependencies ────────────────────────────────────────────────

[ "$(uname -s)" = Linux ] || die "CiderLossless currently supports Linux only."
[ "$(uname -m)" = x86_64 ] || die "CiderLossless currently supports x86_64 only (found $(uname -m))."
for tool in curl tar sha256sum awk; do have "$tool" || die "'$tool' is required."; done

# Read the linker cache once: `ldconfig -p | grep -q` makes ldconfig die of SIGPIPE,
# which pipefail turns into a false "missing".
missing_libs() {
    local cache lib
    cache=$( (ldconfig -p || /sbin/ldconfig -p) 2>/dev/null || true)
    for lib in libvlc.so.5 libasound.so.2 libcurl.so.4 libssl.so.3 libcrypto.so.3; do
        case "$cache" in
            *"$lib "*) ;;
            *) compgen -G "/usr/lib*/$lib" >/dev/null || compgen -G "/usr/lib/*-linux-gnu/$lib" >/dev/null \
                   || echo "$lib" ;;
        esac
    done
}

install_deps() {
    local sudo=""; [ "$(id -u)" = 0 ] || sudo=sudo
    if have pacman; then $sudo pacman -S --needed --noconfirm vlc alsa-lib curl openssl
    elif have apt-get; then $sudo apt-get update && $sudo apt-get install -y libvlc5 vlc-plugin-base libcurl4 libssl3
    elif have dnf; then $sudo dnf install -y vlc-libs alsa-lib libcurl openssl-libs
    elif have zypper; then $sudo zypper install -y libvlc5 vlc-noX libasound2 libcurl4 libopenssl3
    else die "No supported package manager found; install libvlc, libcurl and OpenSSL 3 yourself."
    fi
}

missing=$(missing_libs | tr '\n' ' ')
if [ -n "$missing" ]; then
    if [ "$INSTALL_DEPS" = 1 ]; then
        step "Installing system libraries"
        install_deps
    else
        die "missing system libraries: $missing
Install VLC (libvlc), alsa-lib, libcurl and OpenSSL 3, or re-run with --install-deps."
    fi
fi

# ── Download the release ─────────────────────────────────────────────────────

TOKEN="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
if [ -z "$TOKEN" ] && have gh; then TOKEN=$(gh auth token 2>/dev/null || true); fi

api() {
    local auth=()
    [ -n "$TOKEN" ] && auth=(-H "Authorization: Bearer $TOKEN")
    curl -fsSL --retry 3 -H "X-GitHub-Api-Version: 2022-11-28" "${auth[@]}" "$@"
}

if [ "$VERSION" = latest ]; then release_path=latest; else release_path="tags/$VERSION"; fi
release_json=$(api -H "Accept: application/vnd.github+json" \
    "https://api.github.com/repos/$REPO/releases/$release_path") \
    || die "could not read the $VERSION release of $REPO. If the repository is private, set GITHUB_TOKEN or sign in with 'gh auth login'."

tag=$(printf '%s\n' "$release_json" | sed -n 's/^  "tag_name": "\(.*\)",$/\1/p' | head -n1)
[ -n "$tag" ] || die "could not parse the release tag."

# Asset API URL for a file name. The assets endpoint works for private repos too.
asset_url() {
    printf '%s\n' "$release_json" | awk -v want="$1" '
        /"url": ".*\/releases\/assets\/[0-9]+"/ { match($0, /https:[^"]+/); url = substr($0, RSTART, RLENGTH) }
        /"name": "/ && url != "" { n = $0; sub(/.*"name": "/, "", n); sub(/".*/, "", n); if (n == want) { print url; exit } url = "" }'
}

installed=$(cat "$INSTALL_DIR/VERSION" 2>/dev/null || true)
plugin_present() {
    local d
    while read -r d; do
        [ -n "$d" ] || continue
        [ -f "$d/$PLUGIN_ID/plugin.js" ] || return 1
    done < <(cider_plugin_dirs)
}
if [ "$installed" = "$tag" ] && [ "$FORCE" = 0 ] && { [ "$NO_PLUGIN" = 1 ] || plugin_present; }; then
    echo "CiderLossless $tag is already installed and up to date (use --force to reinstall)."
    exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

ENGINE_TGZ=cider-lossless-engine-linux-x86_64.tar.gz
PLUGIN_TGZ=cider-lossless-plugin.tar.gz

if [ -n "$installed" ] && [ "$installed" != "$tag" ]; then
    step "Updating CiderLossless $installed → $tag"
else
    step "Downloading CiderLossless $tag"
fi
for f in "$ENGINE_TGZ" "$PLUGIN_TGZ" SHA256SUMS; do
    url=$(asset_url "$f")
    [ -n "$url" ] || die "release $tag has no asset named $f."
    api -H "Accept: application/octet-stream" -o "$tmp/$f" "$url" || die "download of $f failed."
done
(cd "$tmp" && grep -E " ($ENGINE_TGZ|$PLUGIN_TGZ)\$" SHA256SUMS | sha256sum -c --quiet -) \
    || die "checksum verification failed."

# ── Engine ───────────────────────────────────────────────────────────────────

step "Installing engine to $INSTALL_DIR"
if systemd_user_ok; then systemctl --user stop "$SERVICE" >/dev/null 2>&1 || true; fi
rm -rf "$INSTALL_DIR"
mkdir -p "$INSTALL_DIR" "$BIN_DIR"
tar -xzf "$tmp/$ENGINE_TGZ" -C "$INSTALL_DIR" --strip-components=1
ln -sfn "$INSTALL_DIR/cider-lossless-engine" "$BIN_DIR/cider-lossless-engine"
echo "$tag" > "$INSTALL_DIR/VERSION"

if ! ldd "$INSTALL_DIR/cider-lossless-engine" >/dev/null 2>&1 \
    || ldd "$INSTALL_DIR/cider-lossless-engine" | grep -q "not found"; then
    ldd "$INSTALL_DIR/cider-lossless-engine" | grep "not found" >&2 || true
    die "the engine cannot load its libraries; see the list above."
fi

if [ "$SKIP_FAIRPLAY" = 0 ]; then
    step "Fetching Apple's FairPlay libraries (~68 MB, checksum-pinned)"
    "$INSTALL_DIR/fetch-fairplay-libs.sh" || die "FairPlay library download failed; re-run the installer to retry."
fi

# ── Cider plugin ─────────────────────────────────────────────────────────────

if [ "$NO_PLUGIN" = 0 ]; then
    plugin_dirs=$(cider_plugin_dirs)
    if [ -z "$plugin_dirs" ]; then
        plugin_dirs="$CONFIG_HOME/cider/plugins"
        warn "Cider's config directory was not found; installing the plugin to $plugin_dirs anyway."
    fi
    while read -r d; do
        [ -n "$d" ] || continue
        step "Installing Cider plugin to $d/$PLUGIN_ID"
        rm -rf "${d:?}/$PLUGIN_ID"
        mkdir -p "$d/$PLUGIN_ID"
        tar -xzf "$tmp/$PLUGIN_TGZ" -C "$d/$PLUGIN_ID"
    done <<< "$plugin_dirs"
fi

# ── Background service ───────────────────────────────────────────────────────

if [ "$NO_SERVICE" = 0 ]; then
    if systemd_user_ok; then
        step "Installing and starting the $SERVICE user service"
        mkdir -p "$UNIT_DIR"
        cat > "$UNIT_DIR/$SERVICE" <<EOF
[Unit]
Description=CiderLossless engine (FairPlay ALAC playback for Cider)
After=network-online.target sound.target

[Service]
ExecStart=$INSTALL_DIR/cider-lossless-engine
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
EOF
        systemctl --user daemon-reload
        systemctl --user enable --now "$SERVICE" >/dev/null
        for _ in $(seq 1 25); do
            curl -fsS http://127.0.0.1:10769/api/v1/health >/dev/null 2>&1 && break
            sleep 0.2
        done
        curl -fsS http://127.0.0.1:10769/api/v1/health >/dev/null 2>&1 \
            || warn "the engine did not answer on port 10769; check 'journalctl --user -u $SERVICE'."
    else
        warn "systemd user session not available; start the engine yourself with 'cider-lossless-engine'."
    fi
fi

case ":$PATH:" in *":$BIN_DIR:"*) ;; *) warn "$BIN_DIR is not on your PATH." ;; esac

cat <<EOF

${B}CiderLossless $tag installed.${N}
Next: restart Cider. Sign in from the Cider Lossless entry in Cider's main menu (first install only).
Uninstall: re-run this installer with --uninstall.
EOF
