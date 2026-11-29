"""Resolve `cargo` when gate scripts run under sudo with a minimal PATH."""

from __future__ import annotations

import os
import pwd
import shutil


def cargo_executable() -> str:
    if c := os.environ.get("CARGO"):
        return c
    if c := shutil.which("cargo"):
        return c
    candidates: list[str] = []
    sudo_user = os.environ.get("SUDO_USER")
    if sudo_user:
        try:
            candidates.append(
                os.path.join(pwd.getpwnam(sudo_user).pw_dir, ".cargo", "bin", "cargo")
            )
        except KeyError:
            pass
    if home := os.environ.get("HOME"):
        candidates.append(os.path.join(home, ".cargo", "bin", "cargo"))
    candidates.append("/home/ubuntu/.cargo/bin/cargo")
    for path in candidates:
        if os.access(path, os.X_OK):
            return path
    return "cargo"


def cargo_subprocess_env() -> dict[str, str]:
    env = os.environ.copy()
    sudo_user = os.environ.get("SUDO_USER")
    if sudo_user:
        try:
            home = pwd.getpwnam(sudo_user).pw_dir
            env.setdefault("CARGO_HOME", os.path.join(home, ".cargo"))
            env.setdefault("RUSTUP_HOME", os.path.join(home, ".rustup"))
        except KeyError:
            pass
    return env