#!/usr/bin/env bash
# Reproducible isolated Podman verification for real Polkit (`pkexec` + `polkitd` + `dbus-daemon`)
# and `rpmx --elevated-worker` root mutations without touching host `/`.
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

echo "=== Host pre-check ==="
echo "Repo root: $REPO_ROOT"
echo "Binary:    $RPMX_BIN_ABS"
echo "Image:     $IMAGE"
HOST_RPMX_USR_BIN="absent"
[[ -e /usr/bin/rpmx ]] && HOST_RPMX_USR_BIN="present"
HOST_VAR_LIB_RPMX="absent"
[[ -e /var/lib/rpmx ]] && HOST_VAR_LIB_RPMX="present"

# Run inside an ephemeral rootless Podman container:
# - `--rm`: auto-remove container on exit
# - `--init`: provides PID 1 init so unprivileged subshells never have getppid()==1
#             (which pkexec rejects as "Refusing to render service to dead parents.")
# - `--security-opt label=disable`: allows read-only bind mounts without relabeling host xattrs
# - Default rootless capabilities (no `--privileged` required)
podman run --rm --init \
  --security-opt label=disable \
  -v "$RPMX_BIN_ABS:/mnt/rpmx-bin:ro" \
  -v "$POLICY_FILE:/mnt/io.github.aka_0x4C3DD.rpmx.policy:ro" \
  "$IMAGE" \
  bash -euo pipefail -c '
    echo "=== 1. Provisioning container packages (polkit, dbus-daemon, util-linux, sqlite, rpm-build) ==="
    dnf install -y -q --setopt=install_weak_deps=False \
      polkit dbus-daemon util-linux sqlite rpm-build

    echo "=== 2. Installing /usr/bin/rpmx and Polkit policy + container-only test rules ==="
    install -o root -g root -m 0755 /mnt/rpmx-bin /usr/bin/rpmx
    install -d -o root -g root -m 0755 /usr/share/polkit-1/actions
    install -o root -g root -m 0644 /mnt/io.github.aka_0x4C3DD.rpmx.policy \
      /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy

    ls -la /usr/bin/pkexec /usr/bin/rpmx /usr/share/polkit-1/actions/io.github.aka_0x4C3DD.rpmx.policy

    # Start with action-scoped rule ONLY authorizing io.github.aka_0x4C3DD.rpmx.pkexec
    # to prove pkexec matches exec.path=/usr/bin/rpmx + exec.argv1=--elevated-worker.
    install -d -m 0755 /etc/polkit-1/rules.d
    cat << "EOF" > /etc/polkit-1/rules.d/99-rpmx-test.rules
polkit.addRule(function(action, subject) {
    if (subject.user == "testuser" && action.id == "io.github.aka_0x4C3DD.rpmx.pkexec") {
        return polkit.Result.YES;
    }
});
EOF
    chmod 0644 /etc/polkit-1/rules.d/99-rpmx-test.rules

    echo "=== 3. Starting system D-Bus and polkitd inside container ==="
    mkdir -p /run/dbus
    dbus-uuidgen --ensure=/etc/machine-id
    dbus-daemon --system --fork
    /usr/lib/polkit-1/polkitd --no-debug >/tmp/polkitd.log 2>&1 &
    POLKIT_PID=$!
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      if [[ -S /run/dbus/system_bus_socket ]] && kill -0 "$POLKIT_PID" 2>/dev/null; then
        break
      fi
      sleep 0.2
    done
    sleep 0.5
    kill -0 "$POLKIT_PID"

    echo "=== 4. Creating unprivileged testuser (uid 1000) and test artifacts ==="
    useradd -m -u 1000 -s /bin/bash testuser
    [[ "$(id -u testuser)" -eq 1000 ]]

    # Build demo tarball v1.0 and v2.0 as testuser in /tmp
    runuser -u testuser -- bash -euo pipefail -c '\''
      mkdir -p /tmp/tar-v1/demotool-1.0/bin /tmp/tar-v2/demotool-2.0/bin
      cat << "SCRIPT" > /tmp/tar-v1/demotool-1.0/bin/demotool
#!/bin/sh
echo "demotool-v1.0"
SCRIPT
      chmod 0755 /tmp/tar-v1/demotool-1.0/bin/demotool
      tar -czf /tmp/demotool-1.0.tar.gz -C /tmp/tar-v1 .

      cat << "SCRIPT" > /tmp/tar-v2/demotool-2.0/bin/demotool
#!/bin/sh
echo "demotool-v2.0"
SCRIPT
      chmod 0755 /tmp/tar-v2/demotool-2.0/bin/demotool
      tar -czf /tmp/demotool-2.0.tar.gz -C /tmp/tar-v2 .
    '\''
    SHA_V1="$(sha256sum /tmp/demotool-1.0.tar.gz | awk "{print \$1}")"
    SHA_V2="$(sha256sum /tmp/demotool-2.0.tar.gz | awk "{print \$1}")"
    echo "Demo tarball v1 SHA256: $SHA_V1"
    echo "Demo tarball v2 SHA256: $SHA_V2"

    # Build a tiny valid dummy .rpm for native adapter tests
    RPMTOP="/tmp/rpmbuild"
    mkdir -p "$RPMTOP/SPECS" "$RPMTOP/RPMS" "$RPMTOP/BUILD" "$RPMTOP/SRPMS" "$RPMTOP/SOURCES"
    cat << "SPEC" > "$RPMTOP/SPECS/rpmx-dummy.spec"
Name: rpmx-dummy
Version: 1.0
Release: 1
Summary: Ephemeral container RPM for pkexec verification
License: MIT
BuildArch: noarch
%description
Tiny dummy RPM package for verifying native pkexec commit and error propagation.
%install
mkdir -p %{buildroot}/usr/share/rpmx-dummy
echo "native-rpm-ok" > %{buildroot}/usr/share/rpmx-dummy/marker
%files
/usr/share/rpmx-dummy/marker
SPEC
    rpmbuild --define "_topdir $RPMTOP" -bb "$RPMTOP/SPECS/rpmx-dummy.spec" >/dev/null
    DUMMY_RPM="$(find "$RPMTOP/RPMS" -name "rpmx-dummy-*.rpm" | head -n 1)"
    chmod 0644 "$DUMMY_RPM"
    echo "Built dummy RPM: $DUMMY_RPM"

    echo "=== 5a. Phase 1 confirm-required (exit 10, zero pkexec spawn) + Phase 2 real pkexec tarball install ==="
    runuser -u testuser -- bash -euo pipefail -c "
      unset MOCK_BACKEND RPMX_PKEXEC RPMX_ASSUME_ROOT RPMX_SYSTEM_PREFIX RPMX_SYSTEM_STATE_DB RPMX_USER_STATE_DB
      export HOME=/home/testuser USER=testuser LOGNAME=testuser

      set +e
      PLAN_OUT=\$(/usr/bin/rpmx --output json --system install --from tarball --sha256 \"$SHA_V1\" /tmp/demotool-1.0.tar.gz)
      PLAN_RC=\$?
      set -e
      echo \"[5a-plan rc=\$PLAN_RC]\"
      echo \"\$PLAN_OUT\"
      [[ \"\$PLAN_RC\" -eq 10 ]]
      echo \"\$PLAN_OUT\" | grep -q '\''\"type\":\"confirm-required\"'\''
      echo \"\$PLAN_OUT\" | grep -q '\''\"requires_elevation\":true'\''
      [[ ! -e /usr/local/bin/demotool ]]
      [[ ! -e /var/lib/rpmx/state.db ]]

      INSTALL_OUT=\$(umask 077 && /usr/bin/rpmx --output json --yes --system install --from tarball --sha256 \"$SHA_V1\" /tmp/demotool-1.0.tar.gz)
      echo \"[5a-install rc=0]\"
      echo \"\$INSTALL_OUT\"
      echo \"\$INSTALL_OUT\" | grep -q '\''\"type\":\"start\"'\''
      [[ \"\$(echo \"\$INSTALL_OUT\" | grep -c '\''\"type\":\"start\"'\'')\" -eq 1 ]]
      echo \"\$INSTALL_OUT\" | grep -q '\''\"type\":\"done\"'\''
      echo \"\$INSTALL_OUT\" | grep -q '\''\"ok\":true'\''
      [[ \"\$(/usr/local/bin/demotool)\" == \"demotool-v1.0\" ]]
    "

    echo "=== 5b. Verify /var/lib/rpmx/state.db DELETE journal mode, permissions, unprivileged read-only queries, and zero root files in /home/testuser ==="
    stat -c "%a %U:%G %n" /var/lib/rpmx /var/lib/rpmx/state.db /usr/local/bin/demotool
    [[ "$(stat -c "%a" /var/lib/rpmx)" == "755" ]]
    [[ "$(stat -c "%a" /var/lib/rpmx/state.db)" == "644" ]]
    [[ "$(stat -c "%a" /usr/local/bin/demotool)" == "755" ]]
    JOURNAL_MODE="$(sqlite3 /var/lib/rpmx/state.db "PRAGMA journal_mode;")"
    echo "SQLite PRAGMA journal_mode: $JOURNAL_MODE"
    [[ "$JOURNAL_MODE" == "delete" ]]
    [[ ! -e /var/lib/rpmx/state.db-wal ]]
    [[ ! -e /var/lib/rpmx/state.db-shm ]]

    # Also test under 0555 /var/lib/rpmx (read-only directory) AND standard 0755!
    chmod 0555 /var/lib/rpmx
    runuser -u testuser -- bash -euo pipefail -c '\''
      unset MOCK_BACKEND RPMX_PKEXEC RPMX_ASSUME_ROOT
      export HOME=/home/testuser USER=testuser LOGNAME=testuser
      LIST_OUT=$(/usr/bin/rpmx --output json --system list --installed)
      echo "[5b-list under 0555 /var/lib/rpmx]"
      echo "$LIST_OUT" | grep -E "demotool|\"type\":\"done\""
      echo "$LIST_OUT" | grep -q "\"name\":\"demotool-1.0\""

      INFO_OUT=$(/usr/bin/rpmx --output json --system info --from tarball demotool-1.0)
      echo "[5b-info under 0555 /var/lib/rpmx]"
      echo "$INFO_OUT" | grep -q "\"name\":\"demotool-1.0\""

      HIST_OUT=$(/usr/bin/rpmx --output json history)
      echo "[5b-history under 0555 /var/lib/rpmx]"
      echo "$HIST_OUT"
      echo "$HIST_OUT" | grep -q "install demotool-1.0"
    '\''
    chmod 0755 /var/lib/rpmx
    [[ ! -e /var/lib/rpmx/state.db-wal ]]
    [[ ! -e /var/lib/rpmx/state.db-shm ]]

    ROOT_OWNED_IN_HOME="$(find /home/testuser -uid 0)"
    echo "Root-owned files in /home/testuser: [${ROOT_OWNED_IN_HOME}]"
    [[ -z "$ROOT_OWNED_IN_HOME" ]]

    echo "=== 5c. Tarball remove + rollback via real pkexec as testuser ==="
    runuser -u testuser -- bash -euo pipefail -c '\''
      unset MOCK_BACKEND RPMX_PKEXEC RPMX_ASSUME_ROOT
      export HOME=/home/testuser USER=testuser LOGNAME=testuser

      RM_OUT=$(/usr/bin/rpmx --output json --yes --system remove --from tarball demotool)
      echo "[5c-remove rc=0]"
      echo "$RM_OUT"
      echo "$RM_OUT" | grep -q "\"ok\":true"
      [[ ! -e /usr/local/bin/demotool ]]

      # Verify unprivileged Phase-1 rollback plan works against root-created backup dir, then apply rollback!
      set +e
      RB_PLAN=$(/usr/bin/rpmx --output json --system rollback --from tarball 1)
      RB_PLAN_RC=$?
      set -e
      echo "[5c-rollback-plan rc=$RB_PLAN_RC]"
      echo "$RB_PLAN"
      [[ "$RB_PLAN_RC" -eq 10 ]]
      echo "$RB_PLAN" | grep -q "\"requires_elevation\":true"

      RB_OUT=$(/usr/bin/rpmx --output json --yes --system rollback --from tarball 1)
      echo "[5c-rollback-apply rc=0]"
      echo "$RB_OUT"
      echo "$RB_OUT" | grep -q "\"ok\":true"
      [[ "$(/usr/local/bin/demotool)" == "demotool-v1.0" ]]

      # Final remove to leave /usr/local/bin/demotool cleanly uninstalled
      RM2_OUT=$(/usr/bin/rpmx --output json --yes --system remove --from tarball demotool)
      echo "[5c-remove-final rc=0]"
      echo "$RM2_OUT"
      [[ ! -e /usr/local/bin/demotool ]]
    '\''

    echo "=== SQLite state.db contents after install -> remove -> rollback -> remove ==="
    sqlite3 /var/lib/rpmx/state.db "SELECT scope, source, name, version FROM packages;"
    sqlite3 /var/lib/rpmx/state.db "SELECT id, scope, source, op, target, previous_ref, rolled_back FROM tx_journal;"
    sqlite3 /var/lib/rpmx/state.db "SELECT id, scope, source, command, summary FROM history;"

    echo "=== 5d. Native adapter & --elevated-worker boundary / error propagation / commit ==="
    # 5d-1: Verify --elevated-worker strictly rejects --from native (exit 2)
    runuser -u testuser -- bash -euo pipefail -c "
      unset MOCK_BACKEND RPMX_PKEXEC RPMX_ASSUME_ROOT
      set +e
      BAD_EW=\$(/usr/bin/rpmx --output json --elevated-worker --system --yes install --from native \"$DUMMY_RPM\")
      BAD_EW_RC=\$?
      set -e
      echo \"[5d-1 elevated-worker native reject rc=\$BAD_EW_RC]\"
      echo \"\$BAD_EW\"
      [[ \"\$BAD_EW_RC\" -eq 2 ]]
      echo \"\$BAD_EW\" | grep -q '\''\"code\":\"invalid_elevated_worker\"'\''

      # 5d-2: With only io.github.aka_0x4C3DD.rpmx.pkexec authorized, native pkexec /usr/bin/dnf5
      # hits org.freedesktop.policykit.exec (unauthorized without tty agent) -> must map to exit 12 elevation_failed!
      set +e
      DENY_OUT=\$(/usr/bin/rpmx --output json --yes install --from native \"$DUMMY_RPM\")
      DENY_RC=\$?
      set -e
      echo \"[5d-2 native pkexec unauthorized rc=\$DENY_RC]\"
      echo \"\$DENY_OUT\"
      [[ \"\$DENY_RC\" -eq 12 ]]
      echo \"\$DENY_OUT\" | grep -q '\''\"code\":\"elevation_failed\"'\''
    "

    # 5d-3: Authorize testuser for org.freedesktop.policykit.exec in container-only rule and test real native commit + error propagation!
    cat << "EOF" > /etc/polkit-1/rules.d/99-rpmx-test.rules
polkit.addRule(function(action, subject) {
    if (subject.user == "testuser") {
        return polkit.Result.YES;
    }
});
EOF
    sleep 0.5

    runuser -u testuser -- bash -euo pipefail -c "
      unset MOCK_BACKEND RPMX_PKEXEC RPMX_ASSUME_ROOT
      export HOME=/home/testuser USER=testuser LOGNAME=testuser

      # Native install of local dummy RPM via real pkexec /usr/bin/dnf5
      NAT_IN=\$(/usr/bin/rpmx --output json --yes install --from native \"$DUMMY_RPM\")
      echo \"[5d-3 native install rc=0]\"
      echo \"\$NAT_IN\"
      echo \"\$NAT_IN\" | grep -q '\''\"ok\":true'\''
      rpm -q rpmx-dummy
      [[ \"\$(cat /usr/share/rpmx-dummy/marker)\" == \"native-rpm-ok\" ]]

      # Native remove via real pkexec /usr/bin/dnf5
      NAT_RM=\$(/usr/bin/rpmx --output json --yes remove --from native rpmx-dummy)
      echo \"[5d-4 native remove rc=0]\"
      echo \"\$NAT_RM\"
      echo \"\$NAT_RM\" | grep -q '\''\"ok\":true'\''
      if rpm -q rpmx-dummy >/dev/null 2>&1; then
        echo \"ERROR: rpmx-dummy still installed after native remove\" >&2
        exit 1
      fi

      # Native error propagation via pkexec (removing non-installed package -> exit 15 not_found)
      set +e
      NAT_ERR=\$(/usr/bin/rpmx --output json --yes remove --from native rpmx-nonexistent-pkg-xyz)
      NAT_ERR_RC=\$?
      set -e
      echo \"[5d-5 native remove missing rc=\$NAT_ERR_RC]\"
      echo \"\$NAT_ERR\"
      [[ \"\$NAT_ERR_RC\" -eq 15 ]]

      # Tarball error propagation via pkexec --elevated-worker in BOTH --output json AND --output text!
      set +e
      TB_JSON_ERR=\$(/usr/bin/rpmx -v --output json --yes --system remove --from tarball nonexistent-by-testuser)
      TB_JSON_RC=\$?
      TB_TEXT_ERR=\$(/usr/bin/rpmx --output text --yes --system remove --from tarball nonexistent-by-testuser 2>&1)
      TB_TEXT_RC=\$?
      set -e
      echo \"[5d-6 tarball remove missing json rc=\$TB_JSON_RC, text rc=\$TB_TEXT_RC]\"
      echo \"\$TB_JSON_ERR\"
      echo \"\$TB_TEXT_ERR\"
      [[ \"\$TB_JSON_RC\" -eq 15 ]]
      [[ \"\$TB_TEXT_RC\" -eq 15 ]]

      # 5d-7: --delete-data refusals + /var/home redaction smoke check
      set +e
      DEL_NAT=\$(/usr/bin/rpmx --output json --yes remove --from native --delete-data rpmx-dummy)
      DEL_NAT_RC=\$?
      DEL_TB=\$(/usr/bin/rpmx --output json --system --yes remove --from tarball --delete-data demotool)
      DEL_TB_RC=\$?
      DEL_EW=\$(/usr/bin/rpmx --output json --elevated-worker --system --yes remove --from tarball --delete-data demotool)
      DEL_EW_RC=\$?
      set -e
      [[ \"\$DEL_NAT_RC\" -eq 1 ]]
      echo \"\$DEL_NAT\" | grep -q '\''\"code\":\"unsupported_operation\"'\''
      [[ \"\$DEL_TB_RC\" -eq 1 ]]
      echo \"\$DEL_TB\" | grep -q '\''\"code\":\"unsupported_operation\"'\''
      [[ \"\$DEL_EW_RC\" -eq 2 ]]
      echo \"\$DEL_EW\" | grep -q '\''\"code\":\"invalid_elevated_worker\"'\''

      VAR_DIAG=\$(HOME=/var/home/atomicuser USER=atomicuser LOGNAME=atomicuser /usr/bin/rpmx --output json diagnostics --export /tmp/atomic-diag.md)
      echo \"\$VAR_DIAG\" | grep -q '\''\"ok\":true'\''
      if grep -q \"/var/home/atomicuser\" /tmp/atomic-diag.md; then
        echo \"ERROR: unredacted /var/home/atomicuser in /tmp/atomic-diag.md\" >&2
        exit 1
      fi
      if grep -q \"atomicuser\" /tmp/atomic-diag.md; then
        echo \"ERROR: unredacted atomicuser in /tmp/atomic-diag.md\" >&2
        exit 1
      fi
    "

    # Re-verify zero root-owned files under /home/testuser after all operations + check /var/log/rpmx redaction!
    ROOT_OWNED_AFTER="$(find /home/testuser -uid 0)"
    [[ -z "$ROOT_OWNED_AFTER" ]]
    echo "=== /var/log/rpmx check ==="
    if [[ -f /var/log/rpmx/rpmx.log ]]; then
      cat /var/log/rpmx/rpmx.log
      if grep -q "testuser" /var/log/rpmx/rpmx.log; then
        echo "ERROR: unredacted testuser found in /var/log/rpmx/rpmx.log" >&2
        exit 1
      fi
    fi
    echo "PKEXEC_CONTAINER_VERIFICATION_PASSED"
  '

echo "=== Host post-check ==="
AFTER_RPMX_USR_BIN="absent"
[[ -e /usr/bin/rpmx ]] && AFTER_RPMX_USR_BIN="present"
AFTER_VAR_LIB_RPMX="absent"
[[ -e /var/lib/rpmx ]] && AFTER_VAR_LIB_RPMX="present"
[[ "$HOST_RPMX_USR_BIN" == "$AFTER_RPMX_USR_BIN" ]]
[[ "$HOST_VAR_LIB_RPMX" == "$AFTER_VAR_LIB_RPMX" ]]
echo "Host /usr/bin/rpmx: $AFTER_RPMX_USR_BIN (unchanged)"
echo "Host /var/lib/rpmx: $AFTER_VAR_LIB_RPMX (unchanged)"
