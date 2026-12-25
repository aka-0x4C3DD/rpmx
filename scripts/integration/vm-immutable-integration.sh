#!/usr/bin/env sh
# Reproducible real immutable OS VM integration suite (Fedora CoreOS + openSUSE MicroOS).
# Exercises full 3-boot KVM lifecycle: detect -> dry-run -> stage -> reboot -> verify active
# + tarball/flatpak user checks + rpmx-gui --check-updates -> rollback -> reboot -> verify.
set -eu

KIND="${1:-}"
STAGE_DIR="${2:-/var/tmp/rpmx-vm/stage}"
case "$KIND" in
  coreos|microos) ;;
  *)
    echo "Usage: $0 <coreos|microos> [stage_dir]" >&2
    exit 2
    ;;
esac

CACHE_DIR="${RPMX_VM_CACHE_DIR:-/var/tmp/rpmx-vm/cache}"
WORK_PARENT="${RPMX_VM_WORK_DIR:-/var/tmp/rpmx-vm}"

[ -x "$STAGE_DIR/rpmx" ] || { echo "Missing executable $STAGE_DIR/rpmx" >&2; exit 2; }
[ -x "$STAGE_DIR/rpmx-gui" ] || { echo "Missing executable $STAGE_DIR/rpmx-gui" >&2; exit 2; }
[ -f "$STAGE_DIR/rpmx-dummy.rpm" ] || { echo "Missing $STAGE_DIR/rpmx-dummy.rpm" >&2; exit 2; }

if [ "${RPMX_IN_QEMU_CONTAINER:-0}" != "1" ] \
  && { ! command -v qemu-system-x86_64 >/dev/null 2>&1 \
    || ! command -v qemu-img >/dev/null 2>&1 \
    || ! command -v mkfs.ext4 >/dev/null 2>&1 \
    || ! command -v ssh >/dev/null 2>&1; }; then
  command -v podman >/dev/null 2>&1 || {
    echo "Need qemu-system-x86_64/qemu-img/mkfs.ext4/ssh or podman installed." >&2
    exit 2
  }
  mkdir -p "$CACHE_DIR" "$WORK_PARENT"
  HOST_WORK="$(mktemp -d "$WORK_PARENT/podman-vm-$KIND.XXXXXX")"
  trap 'rm -rf "$HOST_WORK"' EXIT
  KVM_DESC="tcg"
  set -- --rm
  if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
    set -- "$@" --device /dev/kvm
    KVM_DESC="/dev/kvm"
  fi
  echo "=== Running QEMU harness via Fedora Podman ($KIND, $KVM_DESC) ==="
  exec_rc=0
  podman run "$@" \
    -e RPMX_IN_QEMU_CONTAINER=1 \
    -e RPMX_VM_CACHE_DIR=/vm-cache \
    -e RPMX_VM_WORK_DIR=/vm-work \
    -e RPMX_VM_REUSE_CACHE="${RPMX_VM_REUSE_CACHE:-0}" \
    -v "$PWD:/work:ro" \
    -v "$CACHE_DIR:/vm-cache" \
    -v "$HOST_WORK:/vm-work" \
    -v "$STAGE_DIR:/vm-stage:ro" \
    -w /work \
    registry.fedoraproject.org/fedora:latest \
    sh /work/scripts/integration/vm-immutable-integration.sh "$KIND" /vm-stage || exec_rc=$?
  exit "$exec_rc"
fi

if [ "${RPMX_IN_QEMU_CONTAINER:-0}" = "1" ] && ! command -v qemu-system-x86_64 >/dev/null 2>&1; then
  dnf install -y --setopt=install_weak_deps=False \
    qemu-system-x86-core qemu-img e2fsprogs openssh-clients curl xz python3 ca-certificates >/dev/null
fi

for cmd in qemu-system-x86_64 qemu-img mkfs.ext4 ssh scp ssh-keygen curl xz python3; do
  command -v "$cmd" >/dev/null 2>&1 || { echo "Missing required tool: $cmd" >&2; exit 2; }
done

mkdir -p "$CACHE_DIR" "$WORK_PARENT"
WORK_DIR="$(mktemp -d "$WORK_PARENT/vm-$KIND.XXXXXX")"
QEMU_PID=""

cleanup() {
  if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
    kill "$QEMU_PID" 2>/dev/null || true
    sleep 1
    kill -9 "$QEMU_PID" 2>/dev/null || true
  fi
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

fetch_base_image() {
  if [ "$KIND" = "coreos" ]; then
    BASE_QCOW2="$CACHE_DIR/fcos.qcow2"
    if [ "${RPMX_VM_REUSE_CACHE:-0}" = "1" ] && [ -f "$BASE_QCOW2" ]; then
      echo "=== Reusing cached Fedora CoreOS QCOW2 ($BASE_QCOW2) ==="
      return 0
    fi
    STREAM_JSON="$WORK_DIR/coreos-stable.json"
    curl --proto '=https' --tlsv1.2 -fsSL -o "$STREAM_JSON" https://builds.coreos.fedoraproject.org/streams/stable.json
    INFO="$(python3 - "$STREAM_JSON" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as fh:
    d = json.load(fh)["architectures"]["x86_64"]["artifacts"]["qemu"]["formats"]["qcow2.xz"]["disk"]
print(d["location"], d["sha256"])
PY
)"
    rm -f "$STREAM_JSON"
    URL="${INFO% *}"
    SHA="${INFO#* }"
    if [ ! -f "$BASE_QCOW2" ] || [ "$(cat "$CACHE_DIR/fcos.sha256" 2>/dev/null || true)" != "$SHA" ]; then
      echo "=== Downloading Fedora CoreOS QCOW2 ($SHA) ==="
      rm -f "$CACHE_DIR/fcos.qcow2.xz.part" "$CACHE_DIR/fcos.qcow2.part"
      curl --proto '=https' --tlsv1.2 -fL --retry 3 -o "$CACHE_DIR/fcos.qcow2.xz.part" "$URL"
      GOT_SHA="$(sha256sum "$CACHE_DIR/fcos.qcow2.xz.part" | awk '{print $1}')"
      [ "$GOT_SHA" = "$SHA" ] || { echo "CoreOS SHA256 mismatch: $GOT_SHA != $SHA" >&2; exit 1; }
      xz -dc "$CACHE_DIR/fcos.qcow2.xz.part" > "$CACHE_DIR/fcos.qcow2.part"
      rm -f "$CACHE_DIR/fcos.qcow2.xz.part"
      mv "$CACHE_DIR/fcos.qcow2.part" "$BASE_QCOW2"
      printf '%s\n' "$SHA" > "$CACHE_DIR/fcos.sha256"
    fi
  else
    BASE_QCOW2="$CACHE_DIR/microos.qcow2"
    if [ "${RPMX_VM_REUSE_CACHE:-0}" = "1" ] && [ -f "$BASE_QCOW2" ]; then
      echo "=== Reusing cached openSUSE MicroOS QCOW2 ($BASE_QCOW2) ==="
      return 0
    fi
    BASE_URL="https://download.opensuse.org/tumbleweed/appliances/openSUSE-MicroOS.x86_64-kvm-and-xen.qcow2"
    SHA_FILE="$WORK_DIR/microos.sha256"
    curl --proto '=https' --tlsv1.2 -fsSL -o "$SHA_FILE" "${BASE_URL}.sha256"
    SHA="$(awk '{print $1}' "$SHA_FILE")"
    rm -f "$SHA_FILE"
    if [ ! -f "$BASE_QCOW2" ] || [ "$(cat "$CACHE_DIR/microos.sha256" 2>/dev/null || true)" != "$SHA" ]; then
      echo "=== Downloading openSUSE MicroOS KVM QCOW2 ($SHA) ==="
      rm -f "$CACHE_DIR/microos.qcow2.part"
      curl --proto '=https' --tlsv1.2 -fL --retry 3 -o "$CACHE_DIR/microos.qcow2.part" "$BASE_URL"
      GOT_SHA="$(sha256sum "$CACHE_DIR/microos.qcow2.part" | awk '{print $1}')"
      [ "$GOT_SHA" = "$SHA" ] || { echo "MicroOS SHA256 mismatch: $GOT_SHA != $SHA" >&2; exit 1; }
      mv "$CACHE_DIR/microos.qcow2.part" "$BASE_QCOW2"
      printf '%s\n' "$SHA" > "$CACHE_DIR/microos.sha256"
    fi
  fi
}

fetch_base_image
qemu-img create -q -f qcow2 -F qcow2 -b "$BASE_QCOW2" "$WORK_DIR/vm.qcow2" 20G

ssh-keygen -q -t ed25519 -N "" -f "$WORK_DIR/id_ed25519"
PUBKEY="$(cat "$WORK_DIR/id_ed25519.pub")"
SSH_PORT="$(python3 -c '
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
')"

if [ "$KIND" = "coreos" ]; then
  SSH_USER="core"
  python3 - "$WORK_DIR/config.ign" "$PUBKEY" <<'PY'
import json, sys
out_path, pubkey = sys.argv[1], sys.argv[2]
cfg = {
    "ignition": {"version": "3.4.0"},
    "passwd": {"users": [{"name": "core", "sshAuthorizedKeys": [pubkey]}]},
    "systemd": {"units": [{"name": "zincati.service", "mask": True}]},
}
with open(out_path, "w", encoding="utf-8") as fh:
    json.dump(cfg, fh)
PY
else
  SSH_USER="rpmx"
  COMB_DIR="$WORK_DIR/comb_root/combustion"
  mkdir -p "$COMB_DIR"
  cat <<EOF > "$COMB_DIR/script"
#!/bin/bash
# combustion: network
set -euo pipefail
mount /var
mount /home
useradd -m -s /bin/bash -g users rpmx
install -d -m 0700 /home/rpmx/.ssh
cat <<'KEYEOF' > /home/rpmx/.ssh/authorized_keys
$PUBKEY
KEYEOF
chmod 0600 /home/rpmx/.ssh/authorized_keys
chown -R rpmx:users /home/rpmx/.ssh
mkdir -p /etc/sudoers.d
printf 'rpmx ALL=(ALL) NOPASSWD: ALL\n' > /etc/sudoers.d/90-rpmx-nopasswd
chmod 0440 /etc/sudoers.d/90-rpmx-nopasswd
systemctl enable sshd.service
systemctl disable transactional-update.timer 2>/dev/null || true
umount /home
umount /var
EOF
  chmod 0755 "$COMB_DIR/script"
  truncate -s 16M "$WORK_DIR/combustion.img"
  mkfs.ext4 -q -F -L combustion -d "$WORK_DIR/comb_root" "$WORK_DIR/combustion.img"
fi

if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
  ACCEL_ARGS="-accel kvm -cpu host"
else
  ACCEL_ARGS="-accel tcg -cpu max"
fi

ssh_vm() {
  ssh -o BatchMode=yes \
    -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null \
    -o ConnectTimeout=5 \
    -o LogLevel=ERROR \
    -i "$WORK_DIR/id_ed25519" \
    -p "$SSH_PORT" \
    "${SSH_USER}@127.0.0.1" "$@"
}

scp_to_vm() {
  scp -q -o BatchMode=yes \
    -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null \
    -o ConnectTimeout=5 \
    -o LogLevel=ERROR \
    -i "$WORK_DIR/id_ed25519" \
    -P "$SSH_PORT" \
    "$1" "${SSH_USER}@127.0.0.1:$2"
}

start_vm() {
  BOOT_MODE="$1"
  EXTRA=""
  if [ "$BOOT_MODE" = "first" ]; then
    if [ "$KIND" = "coreos" ]; then
      EXTRA="-fw_cfg name=opt/com.coreos/config,file=$WORK_DIR/config.ign"
    else
      EXTRA="-drive file=$WORK_DIR/combustion.img,if=virtio,format=raw,readonly=on"
    fi
  fi
  rm -f "$WORK_DIR/qemu.pid"
  # shellcheck disable=SC2086
  qemu-system-x86_64 \
    -M q35 \
    $ACCEL_ARGS \
    -m 2048 \
    -smp 2 \
    -display none \
    -daemonize \
    -pidfile "$WORK_DIR/qemu.pid" \
    -serial file:"$WORK_DIR/console.log" \
    -drive file="$WORK_DIR/vm.qcow2",if=virtio,format=qcow2 \
    -nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:"${SSH_PORT}"-:22 \
    $EXTRA
  QEMU_PID="$(cat "$WORK_DIR/qemu.pid")"

  tries=0
  while ! ssh_vm true 2>/dev/null; do
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
      echo "QEMU exited unexpectedly on $BOOT_MODE boot. Console tail:" >&2
      tail -n 60 "$WORK_DIR/console.log" >&2 || true
      exit 1
    fi
    tries=$((tries + 1))
    if [ "$tries" -ge 120 ]; then
      echo "Timed out waiting for SSH on $KIND ($BOOT_MODE). Console tail:" >&2
      tail -n 60 "$WORK_DIR/console.log" >&2 || true
      exit 1
    fi
    sleep 2
  done
}

poweroff_vm() {
  ssh_vm "sudo systemctl poweroff" >/dev/null 2>&1 || true
  waits=0
  while [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; do
    waits=$((waits + 1))
    if [ "$waits" -ge 60 ]; then
      kill "$QEMU_PID" 2>/dev/null || true
      sleep 1
      break
    fi
    sleep 1
  done
  QEMU_PID=""
}

echo "=== Boot 1: Provision & stage immutable install ($KIND) ==="
start_vm first
scp_to_vm "$STAGE_DIR/rpmx" "/var/tmp/rpmx"
scp_to_vm "$STAGE_DIR/rpmx-gui" "/var/tmp/rpmx-gui"
scp_to_vm "$STAGE_DIR/rpmx-dummy.rpm" "/var/tmp/rpmx-dummy.rpm"
scp_to_vm "$PWD/scripts/integration/offline-container-smoke.sh" "/var/tmp/offline-container-smoke.sh"

ssh_vm "sudo install -m 0755 /var/tmp/rpmx /usr/local/bin/rpmx \
  && sudo install -m 0755 /var/tmp/rpmx-gui /usr/local/bin/rpmx-gui \
  && (command -v restorecon >/dev/null 2>&1 && sudo restorecon /usr/local/bin/rpmx /usr/local/bin/rpmx-gui || true)"

ssh_vm sh -eu <<EOF
/usr/local/bin/rpmx --output json detect > /tmp/detect.ndjson
grep -q '"is_immutable":true' /tmp/detect.ndjson
if [ "$KIND" = "coreos" ]; then
  grep -q '"package_manager":"rpm-ostree"' /tmp/detect.ndjson
else
  grep -q '"package_manager":"transactional-update"' /tmp/detect.ndjson
fi

/usr/local/bin/rpmx --output json history > /tmp/history1.ndjson
sh /var/tmp/offline-container-smoke.sh /usr/local/bin/rpmx

# System tarball split-state + umask 077 + 0o555 DB query + --delete-data boundary checks
mkdir -p /tmp/vm-tar/demotool-1.0/bin
cat <<'SCRIPT' > /tmp/vm-tar/demotool-1.0/bin/demotool
#!/bin/sh
echo "demotool-v1.0"
SCRIPT
chmod 0755 /tmp/vm-tar/demotool-1.0/bin/demotool
tar -czf /tmp/demotool-1.0.tar.gz -C /tmp/vm-tar .
TAR_SHA="\$(sha256sum /tmp/demotool-1.0.tar.gz | awk '{print \$1}')"

set +e
/usr/local/bin/rpmx --output json --system install --from tarball --sha256 "\$TAR_SHA" /tmp/demotool-1.0.tar.gz > /tmp/tar-plan.ndjson
TAR_PLAN_RC=\$?
set -e
[ "\$TAR_PLAN_RC" -eq 10 ]
grep -q '"requires_elevation":true' /tmp/tar-plan.ndjson
[ ! -e /usr/local/bin/demotool ]

sudo sh -c "umask 077 && /usr/local/bin/rpmx --output json --yes --system install --from tarball --sha256 '\$TAR_SHA' /tmp/demotool-1.0.tar.gz" > /tmp/tar-inst.ndjson
grep -q '"ok":true' /tmp/tar-inst.ndjson
[ "\$(/usr/local/bin/demotool)" = "demotool-v1.0" ]
[ "\$(stat -c '%a' /var/lib/rpmx)" = "755" ]
[ "\$(stat -c '%a' /var/lib/rpmx/state.db)" = "644" ]
[ ! -e /var/lib/rpmx/state.db-wal ]
[ ! -e /var/lib/rpmx/state.db-shm ]

sudo chmod 0555 /var/lib/rpmx
/usr/local/bin/rpmx --output json --system list --installed | grep -q '"name":"demotool-1.0"'
/usr/local/bin/rpmx --output json --system info --from tarball demotool-1.0 | grep -q '"name":"demotool-1.0"'
/usr/local/bin/rpmx --output json history | grep -q 'install demotool-1.0'
sudo chmod 0755 /var/lib/rpmx
[ ! -e /var/lib/rpmx/state.db-wal ]
[ ! -e /var/lib/rpmx/state.db-shm ]
[ -z "\$(find "\$HOME" -uid 0)" ]

set +e
/usr/local/bin/rpmx --output json --yes remove --from native --delete-data rpmx-dummy > /tmp/del-native.ndjson
DEL_NAT_RC=\$?
/usr/local/bin/rpmx --output json --system --yes remove --from tarball --delete-data demotool > /tmp/del-tb.ndjson
DEL_TB_RC=\$?
/usr/local/bin/rpmx --output json --elevated-worker --system --yes remove --from tarball --delete-data demotool > /tmp/del-ew.ndjson
DEL_EW_RC=\$?
set -e
[ "\$DEL_NAT_RC" -eq 1 ] && grep -q '"code":"unsupported_operation"' /tmp/del-native.ndjson
[ "\$DEL_TB_RC" -eq 1 ] && grep -q '"code":"unsupported_operation"' /tmp/del-tb.ndjson
[ "\$DEL_EW_RC" -eq 2 ] && grep -q '"code":"invalid_elevated_worker"' /tmp/del-ew.ndjson

if command -v pkexec >/dev/null 2>&1; then
  set +e
  /usr/local/bin/rpmx --output json --yes upgrade > /tmp/pk-deny.ndjson
  PK_DENY_RC=\$?
  set -e
  [ "\$PK_DENY_RC" -eq 12 ] && grep -q '"code":"elevation_failed"' /tmp/pk-deny.ndjson
fi

if [ "$KIND" = "coreos" ]; then
  set +e
  /usr/local/bin/rpmx --output json remove --from native rpmx-nonexistent-pkg > /tmp/ro-miss1.ndjson
  RO_MISS1_RC=\$?
  sudo /usr/local/bin/rpmx --output json --yes remove --from native rpmx-nonexistent-pkg > /tmp/ro-miss2.ndjson
  RO_MISS2_RC=\$?
  set -e
  [ "\$RO_MISS1_RC" -eq 15 ] && grep -q '"code":"not_found"' /tmp/ro-miss1.ndjson
  [ "\$RO_MISS2_RC" -eq 15 ] && grep -q '"code":"not_found"' /tmp/ro-miss2.ndjson

  set +e
  /usr/local/bin/rpmx --output json install --from native /var/tmp/rpmx-dummy.rpm > /tmp/dry.ndjson
  DRY_RC=\$?
  set -e
  [ "\$DRY_RC" -eq 10 ]
  sudo /usr/local/bin/rpmx --output json --yes install --from native /var/tmp/rpmx-dummy.rpm > /tmp/install.ndjson
  grep -q '"ok":true' /tmp/install.ndjson
  grep -q '"staged":true' /tmp/install.ndjson
  grep -q '"reboot_required":true' /tmp/install.ndjson
  if rpm -q rpmx-dummy >/dev/null 2>&1; then
    echo "ERROR: rpmx-dummy unexpectedly installed before reboot" >&2
    exit 1
  fi
else
  set +e
  /usr/local/bin/rpmx --output json sources add --from native dummy https://example.invalid/repo > /tmp/tu-src.ndjson
  TU_SRC_RC=\$?
  /usr/local/bin/rpmx --output json rollback 11..12 > /tmp/tu-rb-range.ndjson
  TU_RB_RC=\$?
  sudo /usr/local/bin/rpmx --output json --yes remove --from native rpmx-nonexistent-pkg > /tmp/tu-miss.ndjson
  TU_MISS_RC=\$?
  set -e
  [ "\$TU_SRC_RC" -eq 1 ] && grep -q '"code":"unsupported_operation"' /tmp/tu-src.ndjson
  [ "\$TU_RB_RC" -eq 1 ] && grep -q '"code":"unsupported_operation"' /tmp/tu-rb-range.ndjson
  [ "\$TU_MISS_RC" -eq 15 ] && grep -q '"code":"not_found"' /tmp/tu-miss.ndjson || { cat /tmp/tu-miss.ndjson >&2; exit 1; }

  set +e
  sudo /usr/local/bin/rpmx --output json --yes install --from native /var/tmp/rpmx-dummy.rpm > /tmp/unsigned.ndjson
  UNSIGNED_RC=\$?
  set -e
  echo "MicroOS unsigned rpm rc=\$UNSIGNED_RC"
  [ "\$UNSIGNED_RC" -eq 13 ] || { cat /tmp/unsigned.ndjson >&2; exit 1; }

  /usr/local/bin/rpmx --output json search --from native tree > /tmp/search.ndjson
  grep -q '"type":"item"' /tmp/search.ndjson || { cat /tmp/search.ndjson >&2; exit 1; }
  set +e
  /usr/local/bin/rpmx --output json install --from native flatpak > /tmp/dry.ndjson
  DRY_RC=\$?
  set -e
  echo "MicroOS dry-run rc=\$DRY_RC"
  [ "\$DRY_RC" -eq 10 ] || { cat /tmp/dry.ndjson >&2; exit 1; }
  sudo /usr/local/bin/rpmx --output json --yes install --from native flatpak > /tmp/install.ndjson
  grep -q '"ok":true' /tmp/install.ndjson || { cat /tmp/install.ndjson >&2; exit 1; }
  grep -q '"staged":true' /tmp/install.ndjson
  grep -q '"reboot_required":true' /tmp/install.ndjson
  if rpm -q flatpak >/dev/null 2>&1; then
    echo "ERROR: flatpak unexpectedly installed before reboot" >&2
    exit 1
  fi
fi

RPMX_CLI_BIN=/usr/local/bin/rpmx /usr/local/bin/rpmx-gui --check-updates
EOF

poweroff_vm

echo "=== Boot 2: Verify post-reboot package + offline/Flatpak user + stage rollback ($KIND) ==="
start_vm reboot

ssh_vm sh -eu <<EOF
/usr/local/bin/rpmx --output json detect | grep -q '"is_immutable":true'
sh /var/tmp/offline-container-smoke.sh /usr/local/bin/rpmx
RPMX_CLI_BIN=/usr/local/bin/rpmx /usr/local/bin/rpmx-gui --check-updates

# Verify system tarball + split-state DB survived reboot, then test remove -> rollback -> remove
[ "\$(/usr/local/bin/demotool)" = "demotool-v1.0" ]
sudo /usr/local/bin/rpmx --output json --yes --system remove --from tarball demotool | grep -q '"ok":true'
[ ! -e /usr/local/bin/demotool ]
set +e
/usr/local/bin/rpmx --output json --system rollback --from tarball 1 > /tmp/tb-rb-plan.ndjson
TB_RB_PLAN_RC=\$?
set -e
[ "\$TB_RB_PLAN_RC" -eq 10 ]
sudo /usr/local/bin/rpmx --output json --yes --system rollback --from tarball 1 | grep -q '"ok":true'
[ "\$(/usr/local/bin/demotool)" = "demotool-v1.0" ]
sudo /usr/local/bin/rpmx --output json --yes --system remove --from tarball demotool | grep -q '"ok":true'
[ ! -e /usr/local/bin/demotool ]

if [ "$KIND" = "coreos" ]; then
  rpm -q rpmx-dummy
  [ "\$(cat /usr/share/rpmx-dummy/marker)" = "installed-by-rpmx" ]
  /usr/local/bin/rpmx --output json list --installed | grep -q 'rpmx-dummy'
  /usr/local/bin/rpmx --output json history > /tmp/ro-hist.ndjson
  grep -q 'deployment' /tmp/ro-hist.ndjson
  RB_ID="\$(sed -n '/"kind":"history-entry"/s/.*"rollback_id":"\([^"][^"]*\)".*/\1/p' /tmp/ro-hist.ndjson | head -n 1)"
  [ -n "\$RB_ID" ]
  set +e
  /usr/local/bin/rpmx --output json rollback nonexistent-id > /tmp/ro-rb-miss.ndjson
  RO_RB_MISS_RC=\$?
  /usr/local/bin/rpmx --output json rollback "\$RB_ID" > /tmp/ro-rb-ok.ndjson
  RO_RB_OK_RC=\$?
  set -e
  [ "\$RO_RB_MISS_RC" -eq 15 ]
  [ "\$RO_RB_OK_RC" -eq 10 ]
else
  rpm -q flatpak
  command -v flatpak
  flatpak --version
  /usr/local/bin/rpmx --output json sources list --from flatpak | grep -q '"ok":true'
  /usr/local/bin/rpmx --output json list --installed | grep -q '"name":"flatpak"'
  /usr/local/bin/rpmx --output json history | grep -q '"kind":"history-entry"'
fi

set +e
/usr/local/bin/rpmx --output json rollback > /tmp/rb-dry.ndjson
RB_DRY_RC=\$?
set -e
[ "\$RB_DRY_RC" -eq 10 ] || { cat /tmp/rb-dry.ndjson >&2; exit 1; }
sudo /usr/local/bin/rpmx --output json --yes rollback > /tmp/rollback.ndjson || {
  cat /tmp/rollback.ndjson >&2 || true
  exit 1
}
grep -q '"ok":true' /tmp/rollback.ndjson
grep -q '"staged":true' /tmp/rollback.ndjson
grep -q '"reboot_required":true' /tmp/rollback.ndjson
if sudo test -f /var/log/rpmx/rpmx.log; then
  GUEST_USER="\${USER:-\$(id -un)}"
  if sudo grep -Eq "(^|[^[:alnum:]_-])\$GUEST_USER(\$|[^[:alnum:]_-])" /var/log/rpmx/rpmx.log; then
    echo "ERROR: unredacted guest user '\$GUEST_USER' found in /var/log/rpmx/rpmx.log" >&2
    exit 1
  fi
  if sudo grep -q "/var/home/\$GUEST_USER" /var/log/rpmx/rpmx.log; then
    echo "ERROR: unredacted /var/home/\$GUEST_USER found in /var/log/rpmx/rpmx.log" >&2
    exit 1
  fi
  if sudo grep -q "/home/\$GUEST_USER" /var/log/rpmx/rpmx.log; then
    echo "ERROR: unredacted /home/\$GUEST_USER found in /var/log/rpmx/rpmx.log" >&2
    exit 1
  fi
fi
EOF

poweroff_vm

echo "=== Boot 3: Verify rollback reverted staged package after reboot ($KIND) ==="
start_vm reboot

ssh_vm sh -eu <<EOF
/usr/local/bin/rpmx --output json detect | grep -q '"is_immutable":true'
if [ "$KIND" = "coreos" ]; then
  if rpm -q rpmx-dummy >/dev/null 2>&1; then
    echo "ERROR: rpmx-dummy still installed after rollback" >&2
    exit 1
  fi
else
  if rpm -q flatpak >/dev/null 2>&1; then
    echo "ERROR: flatpak still installed after rollback" >&2
    exit 1
  fi
fi
/usr/local/bin/rpmx --output json history | grep -q '"ok":true'
EOF

poweroff_vm
echo "VM_IMMUTABLE_INTEGRATION_OK:$KIND"
