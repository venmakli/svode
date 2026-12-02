# Prefer the canonical name, even if it is damaged. Only an absent name
# permits a legacy-only installation to select its previous executable.
select_server() {
    server="$1/svode-server"
    legacy="$1/svode-remote-agent"
    if [ ! -e "$server" ] && [ ! -L "$server" ] && { [ -e "$legacy" ] || [ -L "$legacy" ]; }; then
        server="$legacy"
    fi
}
