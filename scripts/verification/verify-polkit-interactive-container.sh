#!/usr/bin/env bash
# Reproducible isolated Podman verification for interactive Polkit PAM prompts
# (`polkit.Result.AUTH_ADMIN_KEEP`), policy denial (`allow_any=no`), retry/cancel,
# and session authorization caching against an unmodified Polkit policy file.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
RPMX_BIN="${1:-$REPO_ROOT/target/debug/rpmx}"
IMAGE="${RPMX_PKEXEC_IMAGE:-registry.fedoraproject.org/fedora:latest}"

if [[ ! -x "$RPMX_BIN" ]]; then
  echo "error: rpmx binary not found or not executable at: $RPMX_BIN" >&2
  echo "hint: build first with 'cargo build -p rpmx --offline'" >&2
  exit 2
fi

RPMX_BIN_ABS="$(readlink -f "$RPMX_BIN")"
POLICY_FILE="$REPO_ROOT/packaging/policies/io.github.aka_0x4C3DD.rpmx.policy"
if [[ ! -f "$POLICY_FILE" ]]; then
  echo "error: missing polkit policy file: $POLICY_FILE" >&2
  exit 2
fi

HOST_RPMX_USR_BIN="absent"
[[ -e /usr/bin/rpmx ]] && HOST_RPMX_USR_BIN="present"
HOST_VAR_LIB_RPMX="absent"
[[ -e /var/lib/rpmx ]] && HOST_VAR_LIB_RPMX="present"

podman run --rm --init \
  --security-opt label=disable \
  -v "$RPMX_BIN_ABS:/mnt/rpmx-bin:ro" \
  -v "$POLICY_FILE:/mnt/io.github.aka_0x4C3DD.rpmx.policy:ro" \
  "$IMAGE" \
  bash -euo pipefail -c '
    echo "=== 1. Provisioning interactive Polkit container ==="
    dnf install -y --setopt=install_weak_deps=False --setopt=timeout=15 --setopt=minrate=50000 \
      polkit dbus-daemon shadow-utils util-linux python3 tar gzip sqlite procps-ng >/dev/null

    cp /mnt/rpmx-bin /usr/bin/rpmx
    chmod 0755 /usr/bin/rpmx
    cp /mnt/io.github.aka_0x4C3DD.rpmx.policy /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy
    chmod 0644 /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy

    useradd -m -u 1000 -G wheel -s /bin/bash testuser
    echo "testuser:RpmxTestPass!99" | chpasswd

    STAGE_SRC="$(mktemp -d)"
    mkdir -p "$STAGE_SRC/demotool-1.0/bin"
    printf "#!/bin/sh\necho demotool-ok\n" > "$STAGE_SRC/demotool-1.0/bin/demotool"
    chmod 0755 "$STAGE_SRC/demotool-1.0/bin/demotool"
    tar -C "$STAGE_SRC" -czf /tmp/demotool-1.0.tar.gz demotool-1.0
    DEMOTOOL_SHA="$(sha256sum /tmp/demotool-1.0.tar.gz | awk "{print \$1}")"
    rm -rf "$STAGE_SRC"

    mkdir -p /run/dbus /var/lib/polkit-1
    dbus-uuidgen --ensure=/etc/machine-id
    dbus-daemon --system --fork
    /usr/lib/polkit-1/polkitd --no-debug >/tmp/polkitd.log 2>&1 &
    POLKIT_PID=$!
    trap "kill $POLKIT_PID 2>/dev/null || true" EXIT

    READY=0
    for _ in $(seq 1 40); do
      if [[ -S /run/dbus/system_bus_socket ]] && pkaction --action-id io.github.aka_0x4C3DD.rpmx.pkexec >/dev/null 2>&1; then
        READY=1
        break
      fi
      sleep 0.1
    done
    [[ "$READY" -eq 1 ]]

    echo "=== 2. Case 0: Unmodified allow_any=no rejects unprivileged caller ==="
    set +e
    OUT0="$(runuser -u testuser -- env HOME=/home/testuser USER=testuser LOGNAME=testuser \
      /usr/bin/rpmx --output json --system --yes install --from tarball --sha256 "$DEMOTOOL_SHA" \
      /tmp/demotool-1.0.tar.gz 2>&1)"
    RC0=$?
    set -e
    if [[ "$RC0" -ne 12 ]]; then
      echo "Case 0 unexpected rc=$RC0 output: $OUT0" >&2
      exit 1
    fi
    echo "$OUT0" | grep -q "\"code\":\"elevation_failed\""
    [[ ! -e /usr/local/bin/demotool ]]
    [[ ! -e /var/lib/rpmx/state.db ]]

    echo "=== 3. Enabling container-only interactive AUTH_ADMIN_KEEP rule ==="
    cat > /etc/polkit-1/rules.d/99-rpmx-interactive-test.rules <<EOF
polkit.addRule(function(action, subject) {
    if (action.id == "io.github.aka_0x4C3DD.rpmx.pkexec" && subject.user == "testuser") {
        return polkit.Result.AUTH_ADMIN_KEEP;
    }
});
EOF
    sleep 1

    echo "=== 4. Cases 1-4: Cancel, Wrong Password, Valid Auth, and AUTH_ADMIN_KEEP Cache ==="
    runuser -u testuser -- env HOME=/home/testuser USER=testuser LOGNAME=testuser \
      DEMOTOOL_SHA="$DEMOTOOL_SHA" python3 - <<"PY"
import json
import os
import pty
import select
import signal
import time

sha = os.environ["DEMOTOOL_SHA"]

def reap_pid(pid, deadline, timed_out):
    def poll_until(end):
        while True:
            waited_pid, st = os.waitpid(pid, os.WNOHANG)
            if waited_pid == pid:
                return st
            if time.time() >= end:
                return None
            time.sleep(0.05)

    if not timed_out:
        st = poll_until(max(deadline, time.time() + 5.0))
        if st is not None:
            return st, False
        timed_out = True
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass
        if sig == signal.SIGTERM:
            st = poll_until(time.time() + 2.0)
            if st is not None:
                return st, timed_out
        else:
            _, st = os.waitpid(pid, 0)
            return st, timed_out

def run_pty(cmd, send_on_prompt=None, prompt_action=None, timeout_sec=15.0):
    pid, fd = pty.fork()
    if pid == 0:
        os.execvp(cmd[0], cmd)
    buf = b""
    acted = False
    timed_out = False
    pre_reaped = None
    deadline = time.time() + timeout_sec
    try:
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                waited_pid, waited_st = os.waitpid(pid, os.WNOHANG)
                if waited_pid == pid:
                    pre_reaped = waited_st
                else:
                    timed_out = True
                break
            r, _, _ = select.select([fd], [], [], min(0.2, remaining))
            if fd in r:
                try:
                    chunk = os.read(fd, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                buf += chunk
                if not acted and b"Password:" in buf:
                    acted = True
                    if prompt_action == "cancel":
                        os.write(fd, b"\x03")
                    elif prompt_action == "sigterm_wait":
                        os.kill(pid, signal.SIGTERM)
                    elif send_on_prompt is not None:
                        os.write(fd, send_on_prompt.encode())
    finally:
        os.close(fd)
    if pre_reaped is not None:
        st = pre_reaped
    else:
        st, timed_out = reap_pid(pid, deadline, timed_out)
    decoded = buf.decode(errors="replace")
    if timed_out:
        raise TimeoutError(
            f"run_pty timed out after {timeout_sec}s for {cmd!r}; output={decoded!r}"
        )
    if os.WIFSIGNALED(st):
        rc = 128 + os.WTERMSIG(st)
    else:
        rc = os.waitstatus_to_exitcode(st)
    return rc, decoded, acted

def parse_json_lines(text):
    out = []
    for line in text.splitlines():
        line = line.strip()
        start = line.find("{\"event\":")
        if start != -1 and line.endswith("}"):
            out.append(json.loads(line[start:]))
    return out

# Case 1: Cancel / dismiss at password prompt (Ctrl-C)
rc1, out1, prompted1 = run_pty(
    ["/usr/bin/rpmx", "--output", "json", "--system", "--yes",
     "install", "--from", "tarball", "--sha256", sha, "/tmp/demotool-1.0.tar.gz"],
    prompt_action="cancel",
)
assert prompted1, f"Case 1: expected password prompt, got: {out1!r}"
assert rc1 in (12, 130, 14), f"Case 1 unexpected rc={rc1}: {out1}"
assert not os.path.exists("/usr/local/bin/demotool"), "Case 1 mutated prefix on cancel"

# Case 2: Wrong password -> PAM failure -> exit 12 elevation_failed
rc2, out2, prompted2 = run_pty(
    ["/usr/bin/rpmx", "--output", "json", "--system", "--yes",
     "install", "--from", "tarball", "--sha256", sha, "/tmp/demotool-1.0.tar.gz"],
    send_on_prompt="WrongPassword!\n",
)
assert prompted2, f"Case 2: expected password prompt, got: {out2!r}"
assert rc2 == 12, f"Case 2 expected exit 12, got rc={rc2}: {out2}"
events2 = parse_json_lines(out2)
assert any(e.get("type") == "error" and e.get("code") == "elevation_failed" for e in events2), f"events2={events2} raw={out2!r}"
assert not os.path.exists("/usr/local/bin/demotool"), "Case 2 mutated prefix on wrong password"

# Case 3: Correct password via direct parent->pkexec (establishes AUTH_ADMIN_KEEP on this PID)
rc3, out3, prompted3 = run_pty(
    ["pkexec", "/usr/bin/rpmx", "--elevated-worker", "--output", "json", "--system", "--yes",
     "install", "--from", "tarball", "--sha256", sha, "/tmp/demotool-1.0.tar.gz"],
    send_on_prompt="RpmxTestPass!99\n",
)
assert prompted3, f"Case 3: expected password prompt, got: {out3!r}"
assert rc3 == 0, f"Case 3 expected exit 0, got rc={rc3}: {out3}"
events3 = parse_json_lines(out3)
assert any(e.get("type") == "done" and e.get("ok") is True for e in events3), events3
assert os.path.exists("/usr/local/bin/demotool"), "Case 3 did not install /usr/local/bin/demotool"

# Case 4: Second privileged operation from same subject PID succeeds via AUTH_ADMIN_KEEP without re-prompt
rc4, out4, prompted4 = run_pty(
    ["pkexec", "/usr/bin/rpmx", "--elevated-worker", "--output", "json", "--system", "--yes",
     "remove", "--from", "tarball", "demotool-1.0"],
)
assert not prompted4, f"Case 4: expected cached auth_admin_keep without prompt, got prompt: {out4!r}"
assert rc4 == 0, f"Case 4 expected exit 0, got rc={rc4}: {out4}"
assert not os.path.exists("/usr/local/bin/demotool"), "Case 4 did not remove demotool"

# Case 5: Install via rpmx -> pkexec prompt, then re-verify state
rc5, out5, prompted5 = run_pty(
    ["/usr/bin/rpmx", "--output", "json", "--system", "--yes",
     "install", "--from", "tarball", "--sha256", sha, "/tmp/demotool-1.0.tar.gz"],
    send_on_prompt="RpmxTestPass!99\n",
)
assert prompted5 and rc5 == 0, f"Case 5 install via rpmx failed rc={rc5}: {out5}"
assert os.path.exists("/usr/local/bin/demotool")
print("PTY_POLKIT_CASES_1_TO_5_OK")
PY

    echo "=== 5. Verify SQLite DELETE mode, DB permissions, and zero root files in home ==="
    [[ -x /usr/local/bin/demotool ]]
    [[ "$(/usr/local/bin/demotool)" == "demotool-ok" ]]
    [[ -f /var/lib/rpmx/state.db ]]
    [[ ! -e /var/lib/rpmx/state.db-wal ]]
    [[ ! -e /var/lib/rpmx/state.db-shm ]]
    JM="$(sqlite3 /var/lib/rpmx/state.db "PRAGMA journal_mode;")"
    [[ "$JM" == "delete" ]]
    DB_MODE="$(stat -c %a /var/lib/rpmx/state.db)"
    [[ "$DB_MODE" == "644" ]]
    ROOT_OWNED="$(find /home/testuser -uid 0)"
    [[ -z "$ROOT_OWNED" ]]

    echo "POLKIT_INTERACTIVE_CONTAINER_VERIFICATION_PASSED"
  '

AFTER_RPMX_USR_BIN="absent"
[[ -e /usr/bin/rpmx ]] && AFTER_RPMX_USR_BIN="present"
AFTER_VAR_LIB_RPMX="absent"
[[ -e /var/lib/rpmx ]] && AFTER_VAR_LIB_RPMX="present"
[[ "$HOST_RPMX_USR_BIN" == "$AFTER_RPMX_USR_BIN" ]]
[[ "$HOST_VAR_LIB_RPMX" == "$AFTER_VAR_LIB_RPMX" ]]
