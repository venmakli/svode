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
        # Keep the existing NUL-delimited exchange, but never mistake a NUL
        # in a metadata file (or a failed read) for a protocol field boundary.
        octets=$( { head -c "$2" "$1" || printf '\000'; } | od -An -v -t o1)
        case "$octets" in
            ''|*" 000"*) printf invalid;;
            *) printf '%b' "$(printf '\\0%s' $octets)";;
        esac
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
    if [ "$HOME"/.svod[e] != "$root" ] && ! exists "$root"; then field absent; return; fi
    if [ -L "$root" ] || [ ! -d "$root" ] || [ ! -r "$root" ] || [ ! -x "$root" ]; then field unknown; return; fi
    root_count=0
    reserved=no
    have_runtimes=no
    is_project=no
    have_pending=no
    for entry in "$root"/* "$root"/.[!.]* "$root"/..?*; do
        # An expanded name is evidence even when stat fails. Only an
        # unmatched literal glob can mean that no names were observed.
        case "$entry" in
            "$root/*"|"$root/.[!.]*"|"$root/..?*") if ! exists "$entry"; then continue; fi;;
        esac
        root_count=$((root_count + 1))
        if [ "$root_count" -gt 256 ]; then field unknown; return; fi
        case "${entry##*/}" in
            .legacy-*) reserved=yes;;
            runtimes) have_runtimes=yes;;
            config.json) is_project=yes;;
            pending-install.json) have_pending=yes;;
        esac
    done
    if [ "$root_count" -eq 0 ]; then field absent; return; fi
    runtimes="$root/runtimes"
    if [ "$have_runtimes" = yes ] || exists "$runtimes"; then
        if [ -L "$runtimes" ] || [ ! -d "$runtimes" ] || [ ! -r "$runtimes" ] || [ ! -x "$runtimes" ]; then field unknown; return; fi
    fi
    set -- "$runtimes"/* "$runtimes"/.[!.]* "$runtimes"/..?*
    runtime_count=0
    for runtime do
        case "$runtime" in
            "$runtimes/*"|"$runtimes/.[!.]*"|"$runtimes/..?*") if ! exists "$runtime"; then continue; fi;;
        esac
        runtime_count=$((runtime_count + 1))
        if [ "$runtime_count" -gt 128 ]; then field unknown; return; fi
    done
    # Preserve the ordinary snapshot shape. A reserved root name is a
    # refusal signal, not a request to open or interpret legacy artifacts.
    if [ "$reserved" = yes ]; then field present-legacy; else field present; fi
    field "$root"
    if [ "$is_project" = yes ] || exists "$root/config.json"; then field yes; else field no; fi
    link "$root/current"
    link "$root/standalone"
    if [ "$have_pending" = yes ] || exists "$root/pending-install.json"; then field yes; record "$root/pending-install.json" 262145; else field no; fi
    for runtime do
        case "$runtime" in
            "$runtimes/*"|"$runtimes/.[!.]*"|"$runtimes/..?*") if ! exists "$runtime"; then continue; fi;;
        esac
        id="${runtime##*/}"
        if [ -L "$runtime" ] || [ ! -d "$runtime" ] || [ ! -r "$runtime" ] || [ ! -x "$runtime" ]; then
            field "$id"; field invalid
            field no; field no; field no; field no
            continue
        fi
        # A genuine ordinary stage may have been interrupted before its
        # record was written. Observe names even when stat fails, and do
        # not confuse a symlink, unreadable or malformed record with absence.
        case "$id" in
            .staging-*)
                if [ "$runtime"/runtime.jso[n] != "$runtime/runtime.json" ] && ! exists "$runtime/runtime.json"; then continue; fi;;
        esac
        field "$id"
        record "$runtime/runtime.json" 65537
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
