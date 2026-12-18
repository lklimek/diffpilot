#!/bin/sh
# Offline image checks; no account, login or credential-store access.
set -eu
name=v13w3-worker-smoke
work_volume=$name-work
image=${1:-v13w3-worker:test}
if docker container inspect "$name" >/dev/null 2>&1 || docker volume inspect "$work_volume" >/dev/null 2>&1; then
    echo 'test container already exists' >&2
    exit 1
fi
cleanup() {
    docker rm -f "$name" >/dev/null 2>&1 || true
    docker volume rm "$work_volume" >/dev/null 2>&1 || true
}
trap cleanup EXIT
docker run --name "$name" --network none --read-only --cap-drop ALL --security-opt no-new-privileges:true \
    --user 10002:10002 --memory 512m --cpus 2 --pids-limit 128 --tmpfs /tmp:uid=10002,gid=10002,mode=0700,size=16m \
    --entrypoint /bin/sh "$image" -ec '
    test "$(id -u)" = 10002
    test -z "${GH_TOKEN:-}"
    test "$CLAUDE_PLUGIN_ROOT" = /etc/codex/claudius
    ! command -v cargo
    ! command -v rustc
    ! command -v github-mcp-server
    codex --version | grep -Fq "0.179.0"
    sr-check format >/dev/null
    git config --system --get-all safe.directory | rg "^\*$"
    python3 /etc/codex/claudius/scripts/validate_report.py /etc/codex/claudius/tests/fixtures/reports/v4-comment-assessments-host.json
    test -r /etc/codex/skills/report-format/references/comment-assessments.md
    test -r /etc/codex/skills/severity/SKILL.md
    # Codex validates system config and checks for bubblewrap when starting with sandboxing enabled (CS2).
    export CODEX_HOME=/tmp/codex
    mkdir "$CODEX_HOME"
    codex app-server --strict-config --print-startup-config -c project_doc_max_bytes=0 \
        -c skills.include_instructions=false -c features.hooks=false >/dev/null
    if ! logs=$(RUST_LOG=codex_app_server=error codex app-server -c "sandbox_mode=\"read-only\"" \
        --listen stdio:// </dev/null 2>&1) || printf "%s\n" "$logs" | grep -Fq "Codex could not find bubblewrap on PATH"; then
        printf "%s\n" "$logs" >&2
        exit 1
    fi
    command -v bwrap
    test -s /usr/share/doc/bubblewrap/copyright
    echo "IM3 offline image checks PASS"
'

docker rm "$name" >/dev/null
docker volume create --label dp.managed=v13w3-worker-smoke "$work_volume" >/dev/null
docker run -d --name "$name" --network none --init --read-only --cap-drop ALL \
    --security-opt no-new-privileges:true --user 10002:10002 --memory 512m --memory-swap 512m --cpus 2 --pids-limit 128 \
    --tmpfs /tmp:uid=10002,gid=10002,mode=0700,size=64m \
    --tmpfs /run/dp:uid=10002,gid=10002,mode=0700,size=1m \
    --mount "source=$work_volume,target=/work" \
    -e HOME=/work/home -e CODEX_HOME=/work/codex "$image" cs1 >/dev/null
# Entry waits for the launcher's first reset. No provider credentials or network.
docker exec "$name" /bin/sh -ec 'test ! -e /run/dp/app.sock'
docker exec -e DP_MEMCAN_URL=http://memcan.invalid/mcp -e DP_MEMCAN_TOKEN=fake-A \
    "$name" python3 /usr/local/bin/worker-config.py cs1
# The reset returns only once app-server accepts connections.
if ! docker exec "$name" python3 -c 'import socket; socket.socket(socket.AF_UNIX).connect("/run/dp/app.sock")'; then
    docker logs "$name"; exit 1
fi
docker exec "$name" /bin/sh -ec '
    test -z "${DP_MEMCAN_TOKEN:-}"
    mkdir -p "$CODEX_HOME/sessions" "$CODEX_HOME/skills" "$HOME/.agents/skills"
    echo thread-history > "$CODEX_HOME/sessions/test.jsonl"
    echo planted > "$CODEX_HOME/AGENTS.md"
    echo planted > "$HOME/AGENTS.md"
'
docker exec -e DP_MEMCAN_URL=http://memcan.invalid/mcp -e DP_MEMCAN_TOKEN=fake-B \
    "$name" python3 /usr/local/bin/worker-config.py cs1
docker exec "$name" /bin/sh -ec '
    test "$(readlink "$CODEX_HOME/config.toml")" = /run/dp/config.toml
    test ! -e "$CODEX_HOME/AGENTS.md"
    test ! -e "$CODEX_HOME/skills"
    test ! -e "$HOME/AGENTS.md"
    test ! -e "$HOME/.agents"
    test "$(cat "$CODEX_HOME/sessions/test.jsonl")" = thread-history
    rg -q fake-B /run/dp/config.toml
    ! rg -q fake-A /run/dp/config.toml
    ! find /work -type f -exec grep -l fake-B {} + | rg .
    mkdir -p /tmp/strict-cs1
    ln -sf /run/dp/config.toml /tmp/strict-cs1/config.toml
    CODEX_HOME=/tmp/strict-cs1 codex app-server --strict-config --print-startup-config \
        -c project_doc_max_bytes=0 -c skills.include_instructions=false -c features.hooks=false >/dev/null
    echo "IM3 job reset, runtime token rotation and persistent thread state PASS"
'
docker exec "$name" python3 /usr/local/bin/worker-config.py cs2
docker exec "$name" /bin/sh -ec '
    rg -Fq "sandbox_mode = \"read-only\"" /run/dp/config.toml
    rg -Fq "shell_tool = false" /run/dp/config.toml
    if rg -q mcp_servers /run/dp/config.toml; then
        echo "unexpected mcp_servers stanza in CS2 config" >&2
        exit 1
    fi
    mkdir -p /tmp/strict-cs2
    ln -sf /run/dp/config.toml /tmp/strict-cs2/config.toml
    CODEX_HOME=/tmp/strict-cs2 codex app-server --strict-config --print-startup-config \
        -c project_doc_max_bytes=0 -c skills.include_instructions=false -c features.hooks=false >/dev/null
    echo "IM3 cs2 strict config preset PASS"
'
