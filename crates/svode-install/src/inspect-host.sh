# Runs from stdin using /bin/sh. No files are written or programs from
# the installed bundle executed. The client interprets installation metadata.
set -eu
LC_ALL=C
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export LC_ALL PATH
field() { printf '%s\000' "$1"; }
exists() { [ -e "$1" ] || [ -L "$1" ]; }
executable() { if [ -f "$1" ] && [ -x "$1" ]; then field yes; else field no; fi; }
record() {
    if [ -f "$1" ] && [ -r "$1" ] && [ ! -L "$1" ]; then
        cat "$1"
    else
        # Invalid or unreadable metadata is not evidence of absence.
        printf invalid
    fi
    printf '\000'
}
link() {
    if [ -L "$1" ]; then readlink "$1" || printf invalid; printf '\000'; else field ''; fi
}
snapshot() {
    case "${HOME:-}" in /*) ;; *) field unknown; return;; esac
    root="$HOME/.svode"
    if [ ! -r "$HOME" ] || [ ! -x "$HOME" ]; then field unknown; return; fi
    if ! exists "$root"; then field absent; return; fi
    if [ ! -d "$root" ] || [ ! -r "$root" ] || [ ! -x "$root" ]; then field unknown; return; fi
    empty=yes
    for entry in "$root"/* "$root"/.[!.]* "$root"/..?*; do
        if exists "$entry"; then empty=no; break; fi
    done
    if [ "$empty" = yes ]; then field absent; return; fi
    if [ -L "$root/runtimes" ]; then field unknown; return; fi
    field present
    field "$root"
    if exists "$root/config.json"; then field yes; else field no; fi
    link "$root/current"
    link "$root/standalone"
    if exists "$root/pending-install.json"; then field yes; record "$root/pending-install.json"; else field no; fi
    for runtime in "$root"/runtimes/desktop-* "$root"/runtimes/standalone-*; do
        if ! exists "$runtime"; then continue; fi
        field "${runtime##*/}"
        if [ -L "$runtime" ]; then field invalid; else record "$runtime/runtime.json"; fi
        executable "$runtime/bin/svode"
        executable "$runtime/bin/svode-mcp"
        if [ -f "$runtime/plugins/svode/.claude-plugin/plugin.json" ]; then field yes; else field no; fi
        select_server "$runtime/bin"
        executable "$server"
    done
    field ''
}
printf 'SVODE-HOST-INSPECTION-1\n'
field "$(/usr/bin/id -un)"
os=$(uname -s)
arch=$(uname -m)
if [ "$os" = Darwin ] && [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then arch=arm64; fi
field "$os"
field "$arch"
# A second observation detects a change while reading without starting the
# launcher (which may not exist). The installation transaction rechecks its
# actual state before any subsequent explicitly approved mutation.
snapshot
snapshot
field end
