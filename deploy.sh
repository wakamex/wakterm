#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$SCRIPT_DIR"
DEST="${DEST:-$HOME/.local/bin}"
TARGET_ROOT="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
SRC="$TARGET_ROOT/release"

usage() {
    echo "Usage: ./deploy.sh [--restart [--notify]] [--no-save] [--wipe-session] [--clean] [--dest DIR]"
    echo ""
    echo "  (no flags)  Build, save manual layout snapshot, copy binaries"
    echo "  --restart   Also kill the mux server (Mac reconnect triggers new binary)"
    echo "              Saves the agent list and catalog first, to compare after restart"
    echo "  --notify    With --restart, have the new mux server ask the agents whose turns"
    echo "              the restart interrupted to continue, and ask the agent working in"
    echo "              this repository to check the deploy; logs to deploy-check.log in"
    echo "              the snapshot"
    echo "  --no-save   Skip wakterm cli save-layout (use when layout/session state is known bad)"
    echo "  --wipe-session  Remove saved session state after restart for a clean session"
    echo "  --clean     Run cargo clean for deployed crates before building"
    echo "  --dest DIR  Deploy binaries into this directory (default: $DEST)"
    echo ""
    echo "After --restart, reconnect from Mac then run:"
    echo "  cd $REPO_ROOT && target/release/wakterm cli restore-layout"
    echo ""
    echo "This script deploys binaries directly into ~/.local/bin."
    echo "To install them system-wide instead:"
    echo "  sudo ./install.sh --system"
    echo ""
    echo "To install or refresh the standalone user service:"
    echo "  ./install-user-service.sh"
}

RESTART=false
NOTIFY=false
SAVE_SESSION=true
WIPE_SESSION=false
CLEAN_BUILD=false
while [ "$#" -gt 0 ]; do
    case "$1" in
        --restart)
            RESTART=true
            shift
            ;;
        --notify)
            NOTIFY=true
            shift
            ;;
        --no-save)
            SAVE_SESSION=false
            shift
            ;;
        --wipe-session)
            WIPE_SESSION=true
            shift
            ;;
        --clean)
            CLEAN_BUILD=true
            shift
            ;;
        --dest)
            DEST="$2"
            shift 2
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            echo "Unknown arg: $1"
            usage
            exit 1
            ;;
    esac
done

SESSION_FILE="${XDG_DATA_HOME:-$HOME/.local/share}/wakterm/session.json"
PREVIOUS_SESSION_FILE="$SESSION_FILE.prev"
LEGACY_SESSION_FILE="${XDG_RUNTIME_DIR:-/run/user/$UID}/wakterm/session.json"
CURRENT_HEAD="$(git -C "$REPO_ROOT" rev-parse --short=8 HEAD)"

binary_matches_head() {
    local bin="$1"
    local path="$2"
    [ -x "$path" ] && "$path" --version 2>/dev/null | grep -q "$CURRENT_HEAD"
}

should_skip_build() {
    if $CLEAN_BUILD; then
        return 1
    fi

    for bin in wakterm wakterm-gui wakterm-mux-server; do
        if ! binary_matches_head "$bin" "$SRC/$bin"; then
            return 1
        fi
        if ! binary_matches_head "$bin" "$DEST/$bin"; then
            return 1
        fi
    done

    return 0
}

if $WIPE_SESSION && ! $RESTART; then
    echo "--wipe-session requires --restart"
    exit 1
fi
if $NOTIFY && ! $RESTART; then
    echo "--notify requires --restart"
    exit 1
fi
if $NOTIFY && ! command -v systemd-run >/dev/null 2>&1; then
    echo "--notify requires systemd-run to outlive the mux restart"
    exit 1
fi

wait_for_exit() {
    local pid="$1"
    local attempts=50

    while kill -0 "$pid" 2>/dev/null; do
        sleep 0.1
        attempts=$((attempts - 1))
        if [ "$attempts" -le 0 ]; then
            echo "  PID $pid did not exit after 5s; sending SIGKILL"
            kill -KILL "$pid"
            break
        fi
    done
}

restart_via_user_service() {
    local unit="wakterm-mux-server.service"
    if ! command -v systemctl >/dev/null 2>&1; then
        return 1
    fi
    if ! systemctl --user cat "$unit" >/dev/null 2>&1; then
        return 1
    fi

    if $WIPE_SESSION; then
        systemctl --user stop "$unit"
        rm -f "$SESSION_FILE" "$PREVIOUS_SESSION_FILE" "$LEGACY_SESSION_FILE"
        echo "  Stopped $unit"
        echo "  Removed $SESSION_FILE"
        systemctl --user start "$unit"
        echo "  Started $unit"
    else
        systemctl --user restart "$unit"
        echo "  Restarted $unit"
    fi
    check_server_protection "$unit"
    return 0
}

# A service that delegates its cgroup should have its server in the
# no-swap child cgroup within seconds of starting; say so loudly if not,
# since the server then swaps under memory pressure and stalls.
check_server_protection() {
    local unit=$1 pid cgroup
    [ "$(systemctl --user show "$unit" -p Delegate --value)" = yes ] || return 0
    for _ in $(seq 1 20); do
        pid=$(systemctl --user show "$unit" -p MainPID --value)
        cgroup=$(cat "/proc/$pid/cgroup" 2>/dev/null || true)
        case "$cgroup" in
            */wakterm-server)
                echo "  The mux server runs in its no-swap cgroup"
                return 0
                ;;
        esac
        sleep 0.5
    done
    echo "  WARNING: the mux server is not in its no-swap cgroup (${cgroup:-no cgroup}); its memory can swap"
}

echo "=== Step 1: Build ==="
if $CLEAN_BUILD; then
    echo "  Cleaning mux/client/server artifacts first"
    cargo clean -p mux -p codec -p wakterm -p wakterm-gui -p wakterm-mux-server
fi
if should_skip_build; then
    echo "  Skipping build; release and deployed binaries already match HEAD ($CURRENT_HEAD)"
else
    CCACHE_DISABLE=1 cargo build --release -p wakterm -p wakterm-gui -p wakterm-mux-server 2>&1 | tail -3
fi
echo ""

# A GUI that cannot start would reach every client that builds this commit.
if command -v xvfb-run >/dev/null; then
    echo "=== Step 1b: Start the GUI ==="
    "$REPO_ROOT/ci/gui-smoke.sh" "$REPO_ROOT/target/release" || { echo "  The GUI does not start; not deploying." >&2; exit 1; }
    echo ""
else
    echo "=== Step 1b: Skip GUI start check (xvfb-run is not installed) ==="
    echo ""
fi

if $SAVE_SESSION; then
    echo "=== Step 2: Save manual layout snapshot ==="
    cd "$REPO_ROOT"
    if [ ! -x "$DEST/wakterm" ]; then
        echo "  Cannot save through the running mux: $DEST/wakterm is not installed"
        echo "  Install once with --no-save, or pass --no-save intentionally"
        exit 1
    fi
    "$DEST/wakterm" cli save-layout
    echo ""
else
    echo "=== Step 2: Skip manual layout snapshot ==="
    echo "  Leaving layout.json/session.json untouched"
    echo ""
fi

if $RESTART; then
    # Use the installed CLI, which matches the running server, before Step 3
    # replaces it.
    SNAPSHOT_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/wakterm/deployments/$(date +%Y%m%d-%H%M%S)-$CURRENT_HEAD"
    echo "=== Step 2b: Save agent snapshot ==="
    mkdir -p "$SNAPSHOT_DIR"
    if "$DEST/wakterm" agent list --format json >"$SNAPSHOT_DIR/agents-before-restart.json" &&
        "$DEST/wakterm" agent catalog >"$SNAPSHOT_DIR/catalog-before-restart.json"; then
        echo "  $SNAPSHOT_DIR"
    else
        echo "  Warning: could not save the agent snapshot; continuing"
    fi
    # The server overwrites the session file seconds after it restarts, so
    # keep the one that records the agents being restored.
    if [ -f "$SESSION_FILE" ]; then
        cp "$SESSION_FILE" "$SNAPSHOT_DIR/session-before-restart.json" ||
            echo "  Warning: could not copy $SESSION_FILE; continuing"
    fi
    echo ""
fi

echo "=== Step 3: Deploy binaries ==="
mkdir -p "$DEST"
if should_skip_build; then
    echo "  Skipping copy; deployed binaries already match HEAD ($CURRENT_HEAD)"
else
    for bin in wakterm wakterm-gui wakterm-mux-server; do
        # Renamed into place, so that a program that runs it meanwhile gets
        # the old one or the new one.
        cp "$SRC/$bin" "$DEST/.$bin.new"
        mv -f "$DEST/.$bin.new" "$DEST/$bin"
        echo "  $bin → $DEST/$bin"
    done
fi
echo "  Version: $($DEST/wakterm --version 2>&1)"
echo ""

if $NOTIFY; then
    echo "=== Step 3b: Request resumed turns and a deploy check ==="
    # The new mux server resumes the turns its restart interrupts when it
    # finds this file, whatever resume_interrupted_agent_turns says.
    mkdir -p "$(dirname "$SESSION_FILE")"
    touch "$(dirname "$SESSION_FILE")/resume-interrupted-turns"
    # The restart ends every process started from a mux pane, including a
    # deploy run from an agent, so the check request runs as its own unit.
    systemd-run --user --quiet --collect \
        --unit="wakterm-deploy-check-$(date +%s)" \
        --setenv=WAKTERM="$DEST/wakterm" \
        "$REPO_ROOT/request-deploy-check.sh" "$SNAPSHOT_DIR" \
        "$(pgrep -f wakterm-mux-server | head -1 || true)" "$REPO_ROOT"
    echo "  Log: $SNAPSHOT_DIR/deploy-check.log"
    echo ""
fi

if $RESTART; then
    echo "=== Step 4: Restart mux server ==="
    if restart_via_user_service; then
        echo ""
        if $WIPE_SESSION; then
            echo "Reconnect from Mac. The user service is running with a clean session."
            echo ""
            echo "To restore tabs manually afterward:"
            echo "  cd /code/wakterm && target/release/wakterm cli restore-layout"
        else
            echo "Reconnect from Mac. Your tabs will be restored automatically"
            echo "(the user service reads session.json on startup)."
        fi
    else
        PID=$(pgrep -f 'wakterm-mux-server.*pid-file' | head -1 || true)
        if [ -n "$PID" ]; then
            kill "$PID"
            wait_for_exit "$PID"
            echo "  Killed PID $PID"
            if $WIPE_SESSION; then
                rm -f "$SESSION_FILE" "$PREVIOUS_SESSION_FILE" "$LEGACY_SESSION_FILE"
                echo "  Removed $SESSION_FILE"
            fi
            echo ""
            if $WIPE_SESSION; then
                echo "Reconnect from Mac. The next server will start with a clean session."
            else
                echo "Reconnect from Mac. Your tabs will be restored automatically"
                echo "(the new server reads session.json on startup)."
            fi
            echo ""
            if $WIPE_SESSION; then
                echo "To restore tabs manually afterward:"
                echo "  cd $REPO_ROOT && target/release/wakterm cli restore-layout"
            fi
        else
            echo "  No running mux server found"
            if $WIPE_SESSION; then
                rm -f "$SESSION_FILE" "$PREVIOUS_SESSION_FILE" "$LEGACY_SESSION_FILE"
                echo "  Removed $SESSION_FILE"
            fi
        fi
    fi
else
    echo "Binaries deployed. Run with --restart to kill the server."
    echo "Or manually: kill \$(pgrep -f 'wakterm-mux-server.*pid-file' | head -1)"
fi

echo ""
echo "Binaries are now installed in $DEST."
echo "To install them system-wide instead:"
echo "  sudo ./install.sh --system"
echo "To install or refresh the standalone user service:"
echo "  ./install-user-service.sh"
