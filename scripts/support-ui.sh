#!/usr/bin/env bash
# Ouvre l'interface locale d'assistance depuis le depot courant.
set -euo pipefail

SCRIPT="$(readlink -f "${BASH_SOURCE[0]}")"
ROOT="$(cd -P "$(dirname "${SCRIPT}")/.." && pwd)"
BIN="${CHECKMATE_BIN:-${HOME}/.local/bin/checkmate}"
ENV_FILE="${HOME}/.config/checkmate-support/ui.env"
if [ -f "${ENV_FILE}" ]; then
    set -a
    # shellcheck disable=SC1090
    . "${ENV_FILE}"
    set +a
fi
export CHECKMATE_SUPPORT_USER="${CHECKMATE_SUPPORT_USER:-checkmate}"
if [ -z "${CHECKMATE_SUPPORT_PASSWORD:-}" ] && [[ " $* " != *" --password-file "* ]]; then
    for file in \
        "${HOME}/.config/checkmate-support/password" \
        "${HOME}/.config/checkmate-support/password.txt" \
        "${HOME}/.config/checkmate-support/dashboard-password.txt"; do
        if [ -f "${file}" ]; then
            set -- "$@" --password-file "${file}"
            break
        fi
    done
fi
if [ -x "${BIN}" ]; then
    exec "${BIN}" support-ui "$@"
fi
cd "${ROOT}/rust"
exec cargo run --quiet -p checkmate-cli --bin checkmate -- support-ui "$@"
