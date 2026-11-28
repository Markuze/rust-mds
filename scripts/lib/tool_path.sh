# shellcheck shell=bash
# sudo's secure_path often omits ~/.cargo/bin; gate scripts need cargo on PATH.
ensure_cargo_path() {
    if command -v cargo >/dev/null 2>&1; then
        export CARGO="${CARGO:-$(command -v cargo)}"
        return 0
    fi
    local d su_home
    for d in \
        "${CARGO_HOME:+$CARGO_HOME/bin}" \
        "${HOME:+$HOME/.cargo/bin}" \
        "/home/ubuntu/.cargo/bin"; do
        [ -n "$d" ] && [ -x "$d/cargo" ] || continue
        export PATH="$d:${PATH:-/usr/bin:/bin}"
        export CARGO="$d/cargo"
        return 0
    done
    if [ -n "${SUDO_USER:-}" ]; then
        su_home=$(getent passwd "$SUDO_USER" 2>/dev/null | cut -d: -f6 || true)
        if [ -n "$su_home" ] && [ -x "$su_home/.cargo/bin/cargo" ]; then
            export PATH="$su_home/.cargo/bin:${PATH:-/usr/bin:/bin}"
            export CARGO="$su_home/.cargo/bin/cargo"
            export CARGO_HOME="${CARGO_HOME:-$su_home/.cargo}"
            export RUSTUP_HOME="${RUSTUP_HOME:-$su_home/.rustup}"
            return 0
        fi
    fi
    printf 'ERROR: cargo not found (tried CARGO_HOME, HOME/.cargo/bin, SUDO_USER)\n' >&2
    return 1
}