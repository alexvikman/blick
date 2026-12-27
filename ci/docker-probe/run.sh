#!/usr/bin/env bash
set -euo pipefail

# Build and run Blick's ephemeral Docker interop & network-chaos probe lab:
#   - TigerVNC direct (standard RFB VNC DES, framebuffer updates, input, clipboard)
#   - OpenSSH bastion + SFTP v3 + known_hosts TOFU + isolated VNC-over-SSH tunnel
#   - OpenSSH host-key mismatch (MITM) fail-closed verification
#   - tc netem degraded link (55ms +-15ms delay, 2% loss)
#   - Wake-on-LAN UDP magic packet end-to-end delivery
#
# Usage:
#   ./ci/docker-probe/run.sh [--keep] [--mac-relay <host[:port]>] [extra probe args...]

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
COMPOSE_DIR="${ROOT_DIR}/ci/docker-probe"
KEEP_CONTAINERS=0
MAC_RELAY_HOST=""
MAC_RELAY_PORT="5900"
EXTRA_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --keep)
      KEEP_CONTAINERS=1
      shift
      ;;
    --mac-relay)
      relay_val="${2:-}"
      if [[ -z "${relay_val}" ]]; then
        echo "Missing host[:port] after --mac-relay" >&2
        exit 2
      fi
      if [[ "${relay_val}" == *:* ]]; then
        MAC_RELAY_HOST="${relay_val%:*}"
        MAC_RELAY_PORT="${relay_val##*:}"
      else
        MAC_RELAY_HOST="${relay_val}"
      fi
      shift 2
      ;;
    *)
      EXTRA_ARGS+=("$1")
      shift
      ;;
  esac
done

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/blick-docker-probe.XXXXXX")"
KEYS_DIR="${WORK_DIR}/keys"
OUT_DIR="${WORK_DIR}/out"
KNOWN_HOSTS="${WORK_DIR}/known_hosts"
mkdir -p "${KEYS_DIR}" "${OUT_DIR}"
chmod 700 "${WORK_DIR}" "${KEYS_DIR}"

AGENT_PID=""
cleanup() {
  if [[ -n "${AGENT_PID}" ]]; then
    kill "${AGENT_PID}" >/dev/null 2>&1 || true
  fi
  if [[ "${KEEP_CONTAINERS}" -eq 0 ]]; then
    docker compose -f "${COMPOSE_DIR}/docker-compose.yml" down -v --remove-orphans >/dev/null 2>&1 || true
  fi
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

# Generate fresh ephemeral credentials and SSH keys (zero static secrets).
# VNC DES uses up to 8 characters; generate 8 hex chars for TigerVNC compatibility.
BLICK_DOCKER_SSH_PASS="$(openssl rand -hex 12)"
BLICK_DOCKER_VNC_PASS="$(openssl rand -hex 4)"
export BLICK_DOCKER_SSH_PASS BLICK_DOCKER_VNC_PASS
export BLICK_DOCKER_KEYS_DIR="${KEYS_DIR}"
export BLICK_DOCKER_OUT_DIR="${OUT_DIR}"
export BLICK_MAC_RELAY_HOST="${MAC_RELAY_HOST}"
export BLICK_MAC_RELAY_PORT="${MAC_RELAY_PORT}"

ssh-keygen -q -t ed25519 -N "" -C "blick-probe-client" -f "${KEYS_DIR}/client_ed25519"
# Separate passphrase-protected key loaded ONLY into an ephemeral ssh-agent to verify agent auth.
AGENT_KEY_PASS="$(openssl rand -hex 8)"
ssh-keygen -q -t ed25519 -N "${AGENT_KEY_PASS}" -C "blick-probe-agent" -f "${KEYS_DIR}/agent_ed25519"
ssh-keygen -q -t ed25519 -N "" -C "blick-ssh-bastion" -f "${KEYS_DIR}/ssh-bastion_host_ed25519_key"
ssh-keygen -q -t ed25519 -N "" -C "blick-ssh-mitm" -f "${KEYS_DIR}/ssh-mitm_host_ed25519_key"
ssh-keygen -q -t ed25519 -N "" -C "blick-netem-vnc" -f "${KEYS_DIR}/netem-vnc_host_ed25519_key"
# Generate a distinct decoy key to pre-seed known_hosts for port 12222 (MITM mismatch check).
ssh-keygen -q -t ed25519 -N "" -C "blick-ssh-mitm-decoy" -f "${KEYS_DIR}/ssh-mitm-decoy_ed25519_key"

AGENT_SOCK="${WORK_DIR}/agent.sock"
eval "$(ssh-agent -s -a "${AGENT_SOCK}")" >/dev/null
AGENT_PID="${SSH_AGENT_PID:-}"
ASKPASS_SCRIPT="${WORK_DIR}/askpass.sh"
cat > "${ASKPASS_SCRIPT}" <<EOF
#!/bin/sh
printf '%s\n' '${AGENT_KEY_PASS}'
EOF
chmod 700 "${ASKPASS_SCRIPT}"
DISPLAY=none SSH_ASKPASS="${ASKPASS_SCRIPT}" SSH_ASKPASS_REQUIRE=force \
  SSH_AUTH_SOCK="${AGENT_SOCK}" ssh-add "${KEYS_DIR}/agent_ed25519" </dev/null >/dev/null 2>&1
rm -f "${ASKPASS_SCRIPT}" "${KEYS_DIR}/agent_ed25519"

echo "==> Building & starting Blick Docker interop lab (TigerVNC, OpenSSH/SFTP, Isolated VNC, MITM, tc netem, WoL)"
docker compose --progress=quiet -f "${COMPOSE_DIR}/docker-compose.yml" build vnc-direct
docker compose --progress=quiet -f "${COMPOSE_DIR}/docker-compose.yml" up -d --wait

# Pre-seed known_hosts ONLY with the decoy key for port 12222 so:
#   - 127.0.0.1:12221 is unseen -> exercises TOFU learn + subsequent match
#   - 127.0.0.1:12222 has a mismatched key -> exercises fail-closed MITM refusal
DECOY_PUB="$(awk '{print $1 " " $2}' "${KEYS_DIR}/ssh-mitm-decoy_ed25519_key.pub")"
printf '[127.0.0.1]:12222 %s\n' "${DECOY_PUB}" > "${KNOWN_HOSTS}"
chmod 600 "${KNOWN_HOSTS}"

export BLICK_DOCKER_USER="probe"
export BLICK_DOCKER_KNOWN_HOSTS="${KNOWN_HOSTS}"
export BLICK_DOCKER_CLIENT_KEY="${KEYS_DIR}/client_ed25519"
export BLICK_DOCKER_AGENT_SOCK="${AGENT_SOCK}"
export BLICK_DOCKER_VNC_DIRECT_PORT="15901"
export BLICK_DOCKER_VNC_NETEM_PORT="15902"
export BLICK_DOCKER_SSH_BASTION_PORT="12221"
export BLICK_DOCKER_SSH_MITM_PORT="12222"
export BLICK_DOCKER_SSH_NETEM_PORT="12223"
export BLICK_DOCKER_WOL_PORT="19009"
export BLICK_DOCKER_WOL_LOG="${OUT_DIR}/wol_received.txt"

CARGO_FEATURES=()
if [[ "$(uname -s)" == "Darwin" ]] && ! xcrun -sdk macosx metal -v >/dev/null 2>&1; then
  CARGO_FEATURES=(--features "blick-app/runtime-shaders")
fi

echo "==> Running Blick headless Docker interop & network-chaos probe"
cd "${ROOT_DIR}"
cargo run --locked -p blick-app \
  ${CARGO_FEATURES[@]+"${CARGO_FEATURES[@]}"} \
  -- --probe --mode=docker \
  ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"}
