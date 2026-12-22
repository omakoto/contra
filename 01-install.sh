#!/usr/bin/env bash
# Build and install the contra binary into Cargo's bin directory (~/.cargo/bin)
# and, on Linux, install its Freedesktop desktop entry and hicolor app icons.

set -euo pipefail

CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

TMP_DESKTOP=""
cleanup() {
    if [[ -n "${TMP_DESKTOP}" ]]; then
        rm -f -- "${TMP_DESKTOP}"
    fi
}
trap cleanup EXIT

cargo install --path . --locked

# Formats an executable path for a Freedesktop `.desktop` `Exec=` key using the
# two-pass escaping required by the Desktop Entry Specification:
#   1. Exec argument quoting/escaping (`%` -> `%%`; wrap in quotes and escape
#      `\`, `"`, `$`, `` ` `` when reserved characters are present).
#   2. Desktop entry `string` value escaping (`\` -> `\\`, plus control chars).
quote_desktop_exec() {
    local arg="$1"
    arg="${arg//%/%%}"
    if [[ "${arg}" =~ [[:space:]\"\'\\\$\`\;\|\&\(\)\<\>\~\*\?\#\=] ]]; then
        arg="${arg//\\/\\\\}"
        arg="${arg//\"/\\\"}"
        arg="${arg//\$/\\\$}"
        arg="${arg//\`/\\\`}"
        arg="\"${arg}\""
    fi
    arg="${arg//\\/\\\\}"
    arg="${arg//$'\t'/\\t}"
    arg="${arg//$'\r'/\\r}"
    arg="${arg//$'\n'/\\n}"
    printf '%s' "${arg}"
}

resolve_abs_executable() {
    local candidate="$1"
    if [[ ! -x "${candidate}" ]]; then
        return 1
    fi
    local dir base abs_dir
    dir="$(dirname -- "${candidate}")"
    base="$(basename -- "${candidate}")"
    abs_dir="$(CDPATH='' cd -- "${dir}" && pwd -P)"
    printf '%s/%s' "${abs_dir}" "${base}"
}

install_linux_desktop_integration() {
    local data_home="${HOME}/.local/share"
    if [[ "${XDG_DATA_HOME:-}" == /* ]]; then
        data_home="${XDG_DATA_HOME}"
    fi
    local apps_dir="${data_home}/applications"
    local icon_root="${data_home}/icons/hicolor"
    local desktop_exec="contra"

    if [[ -n "${CARGO_INSTALL_ROOT:-}" ]]; then
        desktop_exec="$(resolve_abs_executable "${CARGO_INSTALL_ROOT}/bin/contra" || printf '%s' "contra")"
    else
        desktop_exec="$(resolve_abs_executable "${CARGO_HOME:-${HOME}/.cargo}/bin/contra" || printf '%s' "contra")"
    fi

    install -Dm644 assets/contra.svg "${icon_root}/scalable/apps/contra.svg"
    install -Dm644 assets/contra.png "${icon_root}/256x256/apps/contra.png"

    local exec_quoted
    exec_quoted="$(quote_desktop_exec "${desktop_exec}")"
    TMP_DESKTOP="$(mktemp)"

    local replaced=0
    while IFS= read -r line || [[ -n "${line}" ]]; do
        if [[ "${line}" == "Exec=contra --wait %F" ]]; then
            printf 'Exec=%s --wait %%F\n' "${exec_quoted}"
            replaced=1
        else
            printf '%s\n' "${line}"
        fi
    done < assets/contra.desktop > "${TMP_DESKTOP}"

    if [[ "${replaced}" -ne 1 ]]; then
        echo "01-install.sh: assets/contra.desktop is missing expected 'Exec=contra --wait %F' line" >&2
        return 1
    fi

    install -Dm644 "${TMP_DESKTOP}" "${apps_dir}/contra.desktop"

    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database -q "${apps_dir}" || true
    fi
    if [[ -f "${icon_root}/index.theme" || -f "${icon_root}/icon-theme.cache" ]]; then
        if command -v gtk-update-icon-cache >/dev/null 2>&1; then
            gtk-update-icon-cache -q -f -t "${icon_root}" || true
        elif command -v gtk4-update-icon-cache >/dev/null 2>&1; then
            gtk4-update-icon-cache -q -f -t "${icon_root}" || true
        fi
    fi
}

if [[ "$(uname -s)" == "Linux" ]]; then
    install_linux_desktop_integration
fi
