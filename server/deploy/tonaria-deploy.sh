#!/usr/bin/env bash
# Restricted deploy script for tonaria-server (stable + beta channels).
# Intended to be invoked via SSH ForceCommand / authorized_keys command="..."
# (reading SSH_ORIGINAL_COMMAND) or directly as:
#   tonaria-deploy.sh <stable|beta> <tag>
#
# Security properties:
# - Strict allowlist validation on channel and release tag (no shell eval, no path traversal).
# - Downloads binary + SHA-256 manifest from GitHub Releases and verifies checksum before install.
# - Atomic binary replacement with automatic rollback if the systemd unit fails to start.
# - Never modifies firewall (ufw), Docker, VPN interfaces, or the other channel's service.

set -euo pipefail

readonly REPO="SolarStub/Tonaria"
readonly ASSET="tonaria-server-linux-x64"
readonly SHA_ASSET="${ASSET}.sha256"

usage() {
    echo "Usage: tonaria-deploy.sh <stable|beta> <vX.Y.Z[-prerelease]>" >&2
    exit 2
}

# Resolve arguments: prefer explicit CLI args; otherwise parse SSH_ORIGINAL_COMMAND.
if [[ $# -eq 2 ]]; then
    CHANNEL="$1"
    TAG="$2"
elif [[ $# -eq 0 && -n "${SSH_ORIGINAL_COMMAND:-}" ]]; then
    IFS=' ' read -r -a ARGS <<< "${SSH_ORIGINAL_COMMAND}"
    if [[ ${#ARGS[@]} -ne 2 ]]; then
        echo "ERROR: expected exactly 2 arguments (<channel> <tag>)" >&2
        usage
    fi
    CHANNEL="${ARGS[0]}"
    TAG="${ARGS[1]}"
else
    usage
fi

# Strict allowlist validation (prevents command injection and path traversal).
case "${CHANNEL}" in
    stable)
        BIN="/usr/local/bin/tonaria-server"
        SERVICE="tonaria-server"
        ;;
    beta)
        BIN="/usr/local/bin/tonaria-server-beta"
        SERVICE="tonaria-server-beta"
        ;;
    *)
        echo "ERROR: invalid channel '${CHANNEL}' (expected 'stable' or 'beta')" >&2
        exit 2
        ;;
esac

if [[ ! "${TAG}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.]+)?$ ]]; then
    echo "ERROR: invalid release tag '${TAG}'" >&2
    exit 2
fi

if ! systemctl list-unit-files "${SERVICE}.service" --no-legend | grep -q "^${SERVICE}\.service"; then
    echo "ERROR: systemd unit ${SERVICE}.service is not installed on this host" >&2
    exit 1
fi

TMPDIR="$(mktemp -d -t tonaria-deploy.XXXXXX)"
cleanup() {
    rm -rf "${TMPDIR}"
    rm -f "${BIN}.new" "${BIN}.rollback"
}
trap cleanup EXIT

BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
echo "Deploying Tonaria ${TAG} to channel '${CHANNEL}' (${SERVICE})..."

curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --retry-delay 2 \
    -o "${TMPDIR}/${ASSET}" "${BASE_URL}/${ASSET}"
curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --retry-delay 2 \
    -o "${TMPDIR}/${SHA_ASSET}" "${BASE_URL}/${SHA_ASSET}"

(
    cd "${TMPDIR}"
    sha256sum -c "${SHA_ASSET}"
)

NEW_SHA="$(awk '{print $1}' "${TMPDIR}/${SHA_ASSET}")"
if [[ -f "${BIN}" ]]; then
    OLD_SHA="$(sha256sum "${BIN}" | awk '{print $1}')"
    if [[ "${OLD_SHA}" == "${NEW_SHA}" ]] && systemctl is-active --quiet "${SERVICE}"; then
        echo "Already up to date (${NEW_SHA}); ${SERVICE} is active."
        exit 0
    fi
    cp -a "${BIN}" "${TMPDIR}/backup"
fi

# Atomic replacement on the same filesystem.
install -m 0755 -o root -g root "${TMPDIR}/${ASSET}" "${BIN}.new"
mv -f "${BIN}.new" "${BIN}"

if ! systemctl restart "${SERVICE}"; then
    echo "ERROR: systemctl restart ${SERVICE} failed" >&2
fi

sleep 3
RESTARTS="$(systemctl show -p NRestarts --value "${SERVICE}" 2>/dev/null || echo "unknown")"
if systemctl is-active --quiet "${SERVICE}" && [[ "${RESTARTS}" == "0" ]]; then
    echo "Deploy succeeded: ${SERVICE} is active (${TAG}, sha256=${NEW_SHA})."
    exit 0
fi

echo "ERROR: ${SERVICE} failed health check after deploy (NRestarts=${RESTARTS}); rolling back..." >&2
journalctl -u "${SERVICE}" -n 20 --no-pager >&2 || true

if [[ -f "${TMPDIR}/backup" ]]; then
    install -m 0755 -o root -g root "${TMPDIR}/backup" "${BIN}.rollback"
    mv -f "${BIN}.rollback" "${BIN}"
    systemctl restart "${SERVICE}" || true
    echo "Rollback completed." >&2
else
    echo "No previous binary to roll back to." >&2
fi

exit 1
