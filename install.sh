#!/bin/sh
# Install FleetOS and connect it to the coding agents on this machine.
#
#   curl -fsSL https://raw.githubusercontent.com/feryadialoi/fleetos/main/install.sh | sh
#                                    # the latest prebuilt binary for this machine
#   ./install.sh                     # from a checkout: builds this source
#   ./install.sh --build             # builds main with cargo instead of downloading
#   ./install.sh --no-agents         # only the binary
#   ./install.sh --agents "claude pi"
#
# For each agent it finds (claude, codex, agy, opencode, pi, agentos) it registers the fleetos MCP server,
# adds the live-nudge hooks (DESIGN.md section 8) and the fleetos skill and, for claude, codex and agy,
# allows the fleetos tools without a prompt. Every config file it edits is copied to <file>.bak-fleetos first.
# Running it again changes nothing that is already in place.

# shellcheck disable=SC2016  # $bin and $s in single quotes are jq variables, not shell ones

set -eu

usage() {
    cat <<'USAGE'
Install FleetOS and connect it to the coding agents on this machine.

  curl -fsSL https://raw.githubusercontent.com/feryadialoi/fleetos/main/install.sh | sh
                                                       the latest prebuilt binary
  curl -fsSL .../install.sh | sh -s -- --no-agents     only the binary
  curl -fsSL .../install.sh | sh -s -- --build         build main with cargo instead
  ./install.sh                                         from a checkout: builds this source
  ./install.sh --agents "claude pi"                    only these agents

For each agent it finds (claude, codex, agy, opencode, pi, agentos) it registers the fleetos MCP server,
adds the live-nudge hooks and the fleetos skill and, for claude, codex and agy, allows the fleetos tools
without a prompt. Every config file it edits is copied to <file>.bak-fleetos first. Running it again changes
nothing that is already in place.
USAGE
}

REPO="${FLEETOS_REPO:-https://github.com/feryadialoi/fleetos}"
RAW="https://raw.githubusercontent.com/feryadialoi/fleetos/main"
AGENTS="claude codex agy opencode pi agentos"
SETUP_AGENTS=1
BUILD=0

while [ $# -gt 0 ]; do
    case "$1" in
        --no-agents) SETUP_AGENTS=0 ;;
        --build) BUILD=1 ;;
        --agents) shift; AGENTS="${1:?--agents needs a list, such as \"claude pi\"}" ;;
        -h|--help) usage; exit 0 ;;
        *) echo "fleetos install: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
die() { printf 'fleetos install: %s\n' "$*" >&2; exit 1; }

# --- 1. The binary -----------------------------------------------------------------------------

SRC=""
case "$0" in
    */install.sh|install.sh)
        dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
        [ -f "$dir/crates/cli/Cargo.toml" ] && SRC="$dir"
        ;;
esac

# Where fleetos goes: where cargo put it before, so the hooks already written keep their path;
# else ~/.local/bin.
CARGO_BIN="${CARGO_HOME:-$HOME/.cargo}/bin"
if [ -x "$CARGO_BIN/fleetos" ] || [ -x "$CARGO_BIN/comos" ] || { [ -n "$SRC" ] || [ "$BUILD" = 1 ]; }; then
    BIN="$CARGO_BIN/fleetos"
else
    BIN="$HOME/.local/bin/fleetos"
fi

# The release target of this machine, or nothing when no binary is built for it.
target() {
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) echo aarch64-apple-darwin ;;
        Darwin-x86_64) echo x86_64-apple-darwin ;;
        Linux-x86_64) echo x86_64-unknown-linux-musl ;;
        Linux-aarch64|Linux-arm64) echo aarch64-unknown-linux-musl ;;
    esac
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

# Get $1 into the file $2, or stop with why there is none (specs/update.md).
fetch() {
    got=$(curl -sSL -o "$2" -w '%{http_code} %{url_effective}' "$1") || got="000 $1"
    case "$got" in
        200\ *) return 0 ;;
        404\ */releases/download/*)
            tag=${got#*/releases/download/}
            why="FleetOS ${tag%%/*} has no file for this machine yet ($t).
Mac files come some minutes after the others, sometimes much later. Try again later." ;;
        000\ *) why="could not reach $1" ;;
        *) why="the download failed with status ${got%% *}: $1" ;;
    esac
    rm -rf "$tmp"
    die "$why
Nothing was changed."
}

# Download the latest release's binary for the target $1 into $BIN, checked against its sum.
# Stops, changing nothing, when there is none yet or it does not match.
download() {
    t=$1
    command -v curl >/dev/null 2>&1 || die "curl is needed to download fleetos"
    tmp=$(mktemp -d)
    url="$REPO/releases/latest/download/fleetos-$t.tar.gz"
    say "downloading $url"
    fetch "$url" "$tmp/fleetos.tar.gz"
    fetch "$url.sha256" "$tmp/sum"
    if [ "$(sha256 "$tmp/fleetos.tar.gz")" != "$(cut -d' ' -f1 < "$tmp/sum")" ]; then
        rm -rf "$tmp"; die "the download does not match its checksum, so it was not installed. Nothing was changed."
    fi
    tar -xzf "$tmp/fleetos.tar.gz" -C "$tmp"
    mkdir -p "$(dirname "$BIN")"
    # A rename, so a running fleetos (this update's own) keeps its file until it exits.
    cp "$tmp/fleetos" "$BIN.new-fleetos" && chmod 755 "$BIN.new-fleetos" && mv -f "$BIN.new-fleetos" "$BIN"
    rm -rf "$tmp"
}

build() {
    command -v cargo >/dev/null 2>&1 || die "cargo is required to build: install Rust from https://rustup.rs"
    if [ -n "$SRC" ]; then
        say "building $SRC"
        CARGO_INCREMENTAL=0 cargo install --locked --force --path "$SRC/crates/cli"
    else
        say "building $REPO"
        CARGO_INCREMENTAL=0 cargo install --locked --force --git "$REPO" fleetos
    fi
}

step "Installing the fleetos binary"
if [ -n "$SRC" ] || [ "$BUILD" = 1 ]; then
    build
elif [ -n "$(target)" ]; then
    download "$(target)"
else
    say "no prebuilt binary for $(uname -s) $(uname -m), building from source instead"
    BIN="$CARGO_BIN/fleetos"
    build
fi
[ -x "$BIN" ] || die "no fleetos at $BIN"
say "installed $BIN ($("$BIN" --version 2>/dev/null || echo "version unknown"))"
case ":$PATH:" in
    *":$(dirname "$BIN"):"*) ;;
    *) say "note: $(dirname "$BIN") is not on PATH; add it to use fleetos from a shell" ;;
esac

# --- 1b. Moving from ComOS (FleetOS's earlier name), once --------------------------------------

OLD_HOME="${COMOS_HOME:-$HOME/.comos}"
NEW_HOME="${FLEETOS_HOME:-$HOME/.fleetos}"

# Stop the old daemon, so nothing writes to its database while it moves.
stop_comosd() {
    if [ "$(uname -s)" = Linux ] && systemctl --user is-active --quiet comosd 2>/dev/null; then
        systemctl --user stop comosd
        return
    fi
    pid=$(sed -n 's/[^0-9]*\([0-9][0-9]*\).*/\1/p' "$OLD_HOME/comosd.lock" 2>/dev/null | head -n1)
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || return 0
    kill "$pid" 2>/dev/null || return 0
    i=0
    while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 50 ]; do sleep 0.2; i=$((i + 1)); done
}

# A systemd user unit for comosd becomes one for fleetosd.
move_unit() {
    old="$HOME/.config/systemd/user/comosd.service"
    new="$HOME/.config/systemd/user/fleetosd.service"
    [ -f "$old" ] || return 0
    systemctl --user disable comosd >/dev/null 2>&1 || true
    if [ ! -f "$new" ]; then
        sed -e 's/ComOS/FleetOS/g; s/COMOS/FLEETOS/g; s/comos/fleetos/g' "$old" > "$new"
    fi
    rm -f "$old"
    systemctl --user daemon-reload
    systemctl --user enable --now fleetosd >/dev/null
    say "systemd: comosd.service is now fleetosd.service"
}

if [ -d "$OLD_HOME" ] && [ ! -e "$NEW_HOME" ]; then
    step "Moving ComOS to FleetOS"
    stop_comosd
    mv "$OLD_HOME" "$NEW_HOME"
    for f in comos.db comos.db-wal comos.db-shm comosd.log; do
        [ -e "$NEW_HOME/$f" ] && mv "$NEW_HOME/$f" "$NEW_HOME/$(printf '%s' "$f" | sed 's/comos/fleetos/')"
    done
    rm -f "$NEW_HOME/comosd.sock" "$NEW_HOME/comosd.lock"
    if [ -f "$NEW_HOME/config.toml" ]; then
        sed -e 's/ComOS/FleetOS/g; s/mcp__comos/mcp__fleetos/g; s/comos_/fleetos_/g' "$NEW_HOME/config.toml" > "$NEW_HOME/config.toml.tmp" \
            && mv "$NEW_HOME/config.toml.tmp" "$NEW_HOME/config.toml"
    fi
    say "state: $OLD_HOME moved to $NEW_HOME"
    move_unit
fi
for old in "$CARGO_BIN/comos" "$HOME/.local/bin/comos"; do
    if [ -e "$old" ]; then rm -f "$old"; say "removed the old binary $old"; fi
done

[ "$SETUP_AGENTS" = 1 ] || { say "Skipping agent setup (--no-agents)."; exit 0; }
command -v jq >/dev/null 2>&1 || die "jq is required to edit agent configs (brew install jq, apt install jq), or pass --no-agents"

# --- 2. Helpers ----------------------------------------------------------------------------------

# Copy a config file aside once before the first edit.
backup() {
    if [ -f "$1" ] && [ ! -f "$1.bak-fleetos" ]; then cp "$1" "$1.bak-fleetos"; fi
}

# Apply a jq filter to a JSON file in place, creating it from $3 (default {}) when missing.
jq_edit() {
    file="$1"; filter="$2"; init="${3:-"{}"}"
    mkdir -p "$(dirname "$file")"
    backup "$file"
    [ -f "$file" ] || printf '%s\n' "$init" > "$file"
    tmp="$file.tmp-fleetos"
    jq --arg bin "$BIN" "$filter" "$file" > "$tmp" && jq -e . "$tmp" >/dev/null && mv "$tmp" "$file"
}

# A file from integrations/: the checkout's copy, or the one on main.
integration() {
    if [ -n "$SRC" ]; then cp "$SRC/integrations/$1" "$2"; else curl -fsSL "$RAW/integrations/$1" -o "$2"; fi
}

has() { command -v "$1" >/dev/null 2>&1; }

# The fleetos skill (integrations/skill/fleetos/SKILL.md) into a skills folder.
install_skill() {
    mkdir -p "$1/fleetos"
    integration skill/fleetos/SKILL.md "$1/fleetos/SKILL.md"
    say "skill: $1/fleetos/SKILL.md"
}

# --- 3. Each agent -------------------------------------------------------------------------------

# --- 2b. What ComOS (FleetOS's earlier name) registered, taken out once ---------------------------

# Drop the hook entries whose command runs the old `comos hook`.
NO_COMOS_HOOKS='if .hooks then .hooks |= with_entries(.value |= map(select(([.hooks[]?.command // ""] | any(test("comos hook --kind"))) | not))) else . end'

# Remove a value from a JSON list at .permissions.allow, when the file is there.
drop_allow() {
    [ -f "$1" ] && jq -e --arg v "$2" '(.permissions.allow // []) | index($v)' "$1" >/dev/null 2>&1 || return 0
    jq_edit "$1" ".permissions.allow -= [\"$2\"]"
    say "old allow rule $2 removed from $1"
}

forget_claude() {
    if claude mcp get comos >/dev/null 2>&1; then
        claude mcp remove --scope user comos >/dev/null 2>&1 || claude mcp remove comos >/dev/null 2>&1 || true
        say "old MCP server comos removed"
    fi
    f="$HOME/.claude/settings.json"
    if [ -f "$f" ] && grep -q 'comos hook --kind' "$f"; then jq_edit "$f" "$NO_COMOS_HOOKS"; say "old comos hooks removed from $f"; fi
    drop_allow "$f" mcp__comos
    rm -rf "$HOME/.claude/skills/comos"
}

forget_codex() {
    if codex mcp get comos >/dev/null 2>&1; then codex mcp remove comos >/dev/null 2>&1 || true; say "old MCP server comos removed"; fi
    f="${CODEX_HOME:-$HOME/.codex}/hooks.json"
    if [ -f "$f" ] && grep -q 'comos hook --kind' "$f"; then jq_edit "$f" "$NO_COMOS_HOOKS"; say "old comos hooks removed from $f"; fi
}

forget_agy() {
    if agy mcp list 2>/dev/null | grep -qw comos; then agy mcp remove comos >/dev/null 2>&1 || true; say "old MCP server comos removed"; fi
    f="$HOME/.gemini/config/hooks.json"
    if [ -f "$f" ] && jq -e '.comos' "$f" >/dev/null 2>&1; then jq_edit "$f" 'del(.comos)'; say "old comos hooks removed from $f"; fi
    drop_allow "$HOME/.gemini/antigravity-cli/settings.json" 'mcp(comos/*)'
}

forget_opencode() {
    dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
    f="$dir/opencode.json"
    if [ -f "$f" ] && jq -e '.mcp.comos // .mcp.servers.comos' "$f" >/dev/null 2>&1; then
        jq_edit "$f" 'del(.mcp.comos) | if .mcp.servers then del(.mcp.servers.comos) else . end'
        say "old MCP server comos removed from $f"
    fi
    rm -f "$dir/plugins/comos.ts"
}

forget_pi() {
    dir="${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}"
    f="$dir/mcp.json"
    if [ -f "$f" ] && jq -e '.mcpServers.comos' "$f" >/dev/null 2>&1; then
        jq_edit "$f" 'del(.mcpServers.comos)'
        say "old MCP server comos removed from $f"
    fi
    rm -f "$dir/extensions/comos.ts"
}

setup_claude() {
    if claude mcp get fleetos >/dev/null 2>&1; then say "MCP server: already registered"
    else claude mcp add --scope user fleetos -- "$BIN" mcp --kind claude >/dev/null; say "MCP server: registered (user scope)"; fi

    f="$HOME/.claude/settings.json"
    if [ -f "$f" ] && grep -q 'fleetos hook --kind claude' "$f"; then say "hooks: already in $f"
    else
        jq_edit "$f" '
          .hooks.SessionStart = ((.hooks.SessionStart // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind claude idle"), async: true, asyncRewake: true, timeout: 86400}]}])
          | .hooks.Stop = ((.hooks.Stop // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind claude idle"), async: true, asyncRewake: true, timeout: 86400}]}])
          | .hooks.UserPromptSubmit = ((.hooks.UserPromptSubmit // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind claude busy")}]}])'
        say "hooks: added to $f"
    fi
    if jq -e '(.permissions.allow // []) | index("mcp__fleetos")' "$f" >/dev/null 2>&1; then say "allow rule: already in $f"
    else jq_edit "$f" '.permissions.allow = ((.permissions.allow // []) + ["mcp__fleetos"])'; say "allow rule: mcp__fleetos added"; fi
}

setup_codex() {
    if codex mcp get fleetos >/dev/null 2>&1; then say "MCP server: already registered"
    else codex mcp add fleetos -- "$BIN" mcp --kind codex >/dev/null; say "MCP server: registered"; fi

    cfg="${CODEX_HOME:-$HOME/.codex}/config.toml"
    if awk '/^\[/{in_fleetos=($0=="[mcp_servers.fleetos]")} in_fleetos && /^default_tools_approval_mode/{found=1} END{exit !found}' "$cfg"; then
        say "allow rule: already in $cfg"
    else
        backup "$cfg"
        awk '{print} $0=="[mcp_servers.fleetos]"{print "default_tools_approval_mode = \"approve\""}' "$cfg" > "$cfg.tmp-fleetos" && mv "$cfg.tmp-fleetos" "$cfg"
        say "allow rule: default_tools_approval_mode = \"approve\" for fleetos"
    fi

    f="${CODEX_HOME:-$HOME/.codex}/hooks.json"
    if [ -f "$f" ] && grep -q 'fleetos hook --kind codex' "$f"; then say "hooks: already in $f"
    else
        jq_edit "$f" '
          .hooks.UserPromptSubmit = ((.hooks.UserPromptSubmit // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind codex busy"), timeout: 10}]}])
          | .hooks.Stop = ((.hooks.Stop // []) + [{hooks: [{type: "command", command: ($bin + " hook --kind codex stop"), timeout: 10}]}])' '{"hooks":{}}'
        say "hooks: added to $f (codex asks you to trust them once)"
    fi
}

setup_agy() {
    if agy mcp list 2>/dev/null | grep -qw fleetos; then say "MCP server: already registered"
    else agy mcp add fleetos "$BIN" mcp --kind agy >/dev/null; say "MCP server: registered"; fi

    f="$HOME/.gemini/config/hooks.json"
    # PreInvocation marks the session busy, so fleetosd types a nudge into its pane only while idle.
    # SessionStart and PreToolUse tell fleetosd about an agy terminal worker (its session, each
    # tool call); in any other agy session they do nothing.
    if [ -f "$f" ] && grep -q 'terminal-hook PreToolUse' "$f"; then say "hooks: already in $f"
    else
        jq_edit "$f" '.fleetos = {
            PreInvocation: [{type: "command", command: ($bin + " hook --kind agy active"), timeout: 10}],
            Stop: [{type: "command", command: ($bin + " hook --kind agy stop"), timeout: 10}],
            SessionStart: [{type: "command", command: ($bin + " terminal-hook SessionStart"), timeout: 10}],
            PreToolUse: [{matcher: "*", hooks: [{type: "command", command: ($bin + " terminal-hook PreToolUse"), timeout: 10}]}]}'
        say "hooks: added to $f"
    fi
    # The same rule a woken agy gets through --settings; `mcp(fleetos)` alone does not match the tools.
    f="$HOME/.gemini/antigravity-cli/settings.json"
    if jq -e '(.permissions.allow // []) | index("mcp(fleetos/*)")' "$f" >/dev/null 2>&1; then say "allow rule: already in $f"
    else jq_edit "$f" '.permissions.allow = ((.permissions.allow // []) + ["mcp(fleetos/*)"])'; say "allow rule: mcp(fleetos/*) added"; fi
}

setup_opencode() {
    dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
    f="$dir/opencode.json"
    if [ -f "$f" ] && jq -e '.mcp.fleetos // .mcp.servers.fleetos' "$f" >/dev/null 2>&1; then say "MCP server: already in $f"
    else
        jq_edit "$f" '
          {type: "local", command: [$bin, "mcp", "--kind", "opencode"], enabled: true} as $s
          | if .mcp.servers then .mcp.servers.fleetos = $s else .mcp.fleetos = $s end' '{"$schema":"https://opencode.ai/config.json"}'
        say "MCP server: added to $f"
    fi
    mkdir -p "$dir/plugins"
    integration opencode/fleetos.ts "$dir/plugins/fleetos.ts"
    say "plugin: $dir/plugins/fleetos.ts (needs opencode 2.2 or later)"
}

setup_pi() {
    dir="${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}"
    f="$dir/mcp.json"
    if [ -f "$f" ] && jq -e '.mcpServers.fleetos' "$f" >/dev/null 2>&1; then say "MCP server: already in $f"
    else
        jq_edit "$f" '.mcpServers.fleetos = {command: $bin, args: ["mcp", "--kind", "pi"], exposure: "direct"}'
        say "MCP server: added to $f"
    fi
    mkdir -p "$dir/extensions"
    integration pi/fleetos.ts "$dir/extensions/fleetos.ts"
    say "extension: $dir/extensions/fleetos.ts"
    if [ -f "$dir/settings.json" ] && grep -q -- '-builtin:mcp' "$dir/settings.json"; then
        say "note: $dir/settings.json turns MCP off (-builtin:mcp); run pi with -e builtin:mcp to use fleetos"
    fi
}

# An extension of AgentOS: the MCP server, and the channel that brings mail into an open `agentos code`.
# FleetOS's own workers get the server from fleetosd, which wins over this one.
setup_agentos() {
    dir="$(dirname "${AGENTOS_USER_CONFIG:-$HOME/.config/agentos/agentos.jsonc}")/extensions"
    for f in "$dir"/*.jsonc "$dir"/*.json; do
        if [ -f "$f" ] && grep -q '"fleetos"' "$f"; then say "extension: already in $f"; return 0; fi
    done
    mkdir -p "$dir"
    f="$dir/fleetos.jsonc"
    jq -n --arg bin "$BIN" '{
        name: "fleetos",
        mcpServers: {fleetos: {command: $bin, args: ["mcp", "--kind", "agentos"]}},
        channel: {server: "fleetos", env: {FLEETOS_CHANNEL: "1", FLEETOS_ENDPOINT: "${address}"}}}' > "$f.tmp-fleetos"
    mv "$f.tmp-fleetos" "$f"
    say "extension: $f (needs agentos 0.1.44 or later)"
}

for agent in $AGENTS; do
    case "$agent" in
        claude|codex|agy|pi|agentos) found=$(has "$agent" && echo yes || echo no) ;;
        opencode) found=$( { has opencode || [ -x "$HOME/.opencode/bin/opencode" ]; } && echo yes || echo no) ;;
        *) die "unknown agent $agent (claude, codex, agy, opencode, pi, agentos)" ;;
    esac
    step "$agent"
    if [ "$found" = no ]; then say "not installed, skipped"; continue; fi
    # AgentOS came after ComOS, so it has nothing of that name.
    [ "$agent" = agentos ] || "forget_$agent"
    "setup_$agent"
    case "$agent" in
        claude) install_skill "$HOME/.claude/skills" ;;
        *) shared_skill=1 ;;
    esac
done

# Codex, agy, OpenCode, Pi and AgentOS all read the shared Agent Skills folder.
if [ "${shared_skill:-0}" = 1 ]; then
    rm -rf "$HOME/.agents/skills/comos"
    step "shared skill"
    install_skill "$HOME/.agents/skills"
fi

step "Done"
say "Restart running agent sessions to pick up fleetos. Pair machines with: fleetos hosts, fleetos pair."
