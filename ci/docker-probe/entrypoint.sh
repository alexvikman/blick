#!/usr/bin/env bash
set -euo pipefail

ROLE="${PROBE_ROLE:?PROBE_ROLE is required}"
PROBE_USER="${PROBE_USER:-probe}"
PROBE_PASS="${PROBE_PASS:?PROBE_PASS is required}"

echo "${PROBE_USER}:${PROBE_PASS}" | chpasswd

start_tigervnc() {
  local vnc_pass="${PROBE_VNC_PASS:?PROBE_VNC_PASS is required}"
  local pass_file="/tmp/vncpass"
  printf '%s\n' "${vnc_pass}" | vncpasswd -f > "${pass_file}"
  chmod 600 "${pass_file}"

  Xtigervnc :1 \
    -rfbport 5900 \
    -geometry 1280x720 \
    -depth 24 \
    -SecurityTypes VncAuth \
    -PasswordFile "${pass_file}" \
    -localhost no \
    -AlwaysShared \
    -desktop "blick-docker-${ROLE}" &
  local vnc_pid=$!

  # Wait until X11 socket is accepting connections, then cycle background colors
  # so connected RFB clients observe continuous non-black framebuffer updates.
  for _ in $(seq 1 40); do
    if DISPLAY=:1 xsetroot -solid "#1d4ed8" >/dev/null 2>&1; then
      break
    fi
    sleep 0.1
  done

  (
    colors=("#1d4ed8" "#0f766e" "#4338ca" "#2563eb" "#0369a1")
    idx=0
    while kill -0 "${vnc_pid}" 2>/dev/null; do
      DISPLAY=:1 xsetroot -solid "${colors[$idx]}" >/dev/null 2>&1 || true
      idx=$(( (idx + 1) % ${#colors[@]} ))
      sleep 0.35
    done
  ) &

  trap 'kill "${vnc_pid}" 2>/dev/null || true' EXIT TERM INT
  wait "${vnc_pid}"
}

configure_sshd() {
  local key_role="$1"
  install -d -m 700 -o "${PROBE_USER}" -g "${PROBE_USER}" "/home/${PROBE_USER}/.ssh"
  : > "/home/${PROBE_USER}/.ssh/authorized_keys"
  if [[ -f /run/probe-keys/client_ed25519.pub ]]; then
    cat /run/probe-keys/client_ed25519.pub >> "/home/${PROBE_USER}/.ssh/authorized_keys"
  fi
  if [[ -f /run/probe-keys/agent_ed25519.pub ]]; then
    cat /run/probe-keys/agent_ed25519.pub >> "/home/${PROBE_USER}/.ssh/authorized_keys"
  fi
  chmod 600 "/home/${PROBE_USER}/.ssh/authorized_keys"
  chown "${PROBE_USER}:${PROBE_USER}" "/home/${PROBE_USER}/.ssh/authorized_keys"

  # Seed deterministic fixture files for SFTP probes.
  install -d -m 755 -o "${PROBE_USER}" -g "${PROBE_USER}" "/home/${PROBE_USER}/probe-work"
  printf 'BLICK_DOCKER_SEED_OK\n' > "/home/${PROBE_USER}/probe-work/seed.txt"
  chown "${PROBE_USER}:${PROBE_USER}" "/home/${PROBE_USER}/probe-work/seed.txt"

  local host_key_src="/run/probe-keys/${key_role}_host_ed25519_key"
  local host_key_dst="/etc/ssh/ssh_host_ed25519_key"
  install -m 600 "${host_key_src}" "${host_key_dst}"

  cat > /etc/ssh/sshd_config <<EOF
Port 22
ListenAddress 0.0.0.0
HostKey ${host_key_dst}
PermitRootLogin no
PasswordAuthentication yes
KbdInteractiveAuthentication no
PubkeyAuthentication yes
AllowTcpForwarding yes
GatewayPorts no
UseDNS no
Subsystem sftp internal-sftp
EOF
}

case "${ROLE}" in
  vnc-direct|vnc-isolated)
    start_tigervnc
    ;;

  netem-vnc)
    if ! tc qdisc replace dev eth0 root netem delay 55ms 15ms loss 2%; then
      echo "warning: tc netem unavailable in container kernel; continuing without shaping" >&2
    fi
    configure_sshd "netem-vnc"
    /usr/sbin/sshd -e
    if [[ -n "${BLICK_MAC_RELAY_HOST:-}" ]]; then
      exec socat "TCP-LISTEN:5900,fork,reuseaddr" "TCP:${BLICK_MAC_RELAY_HOST}:${BLICK_MAC_RELAY_PORT:-5900}"
    fi
    start_tigervnc
    ;;

  ssh-bastion|ssh-mitm)
    configure_sshd "${ROLE}"
    exec /usr/sbin/sshd -D -e
    ;;

  wol-sink)
    exec python3 - <<'PY'
import os, socket

os.makedirs("/run/probe-out", exist_ok=True)
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.bind(("0.0.0.0", 9))

with open("/run/probe-out/wol_ready", "w", encoding="utf-8") as f:
    f.write("ready\n")

while True:
    data, addr = sock.recvfrom(1024)
    if len(data) == 102 and data[:6] == b"\xff" * 6:
        mac = data[6:12]
        if data[6:] == mac * 16:
            mac_str = ":".join(f"{b:02x}" for b in mac)
            with open("/run/probe-out/wol_received.txt", "a", encoding="utf-8") as f:
                f.write(f"{mac_str}\n")
                f.flush()
PY
    ;;

  *)
    echo "Unknown PROBE_ROLE: ${ROLE}" >&2
    exit 2
    ;;
esac
