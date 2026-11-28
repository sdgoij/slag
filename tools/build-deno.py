#!/usr/bin/env python3
"""Build Deno from a pinned commit with Slag as the JavaScript engine.

Deno selects its engine at the workspace root: the dependency named ``v8`` is
the ``deno_v8`` facade (``deno/libs/deno_v8``), and the facade's ``v8`` feature
(turned on by ``deno/cli/Cargo.toml``'s default) pulls in ``rusty_v8`` -- the
crates.io crate whose package name is literally ``v8``. This script redirects
that crate to Slag's implementation (``crates/v8``, which declares
``name = "v8"``) with a cargo ``[patch.crates-io]``.

A cargo patch only applies when the patched crate's version satisfies the
requirement, so the facade's ``rusty_v8`` requirement is rewritten to the
bridge's own version for the duration of the build and restored afterwards.
The rewrite is transient: the checkout goes back to its committed manifest, so
only ``Cargo.lock`` is left modified (the reconcile below).

The patch is handed to cargo through ``--config``, the same mechanism as Deno's
own ``.cargo/local-build.toml``, so the checkout's sources are never edited.

The checkout's ``Cargo.lock`` is reconciled once, on the first run: a plain
resolve (``cargo metadata``) adds the patched engine's path packages and moves
only what its pins require (Cranelift 0.117 -> the engine's pin,
unicode-normalization). It deliberately is NOT a ``cargo update``: a full
re-selection fails outright once a crate the checkout pins has been yanked
(deno's ``deno_semver`` requires ``hipstr ^0.6``, and that version is yanked --
a plain resolve keeps the locked copy, a full update refuses to pick it). The
same reason leaves ``locked-tripwire`` -- a crates.io trap that
``compile_error!``s in every published version except the stub the lock pins --
at its committed stub instead of needing a pin-back. The reconcile logs every
lock entry it moved, and the build itself runs with ``--locked``, so nothing
resolves beyond the reconciled lock.

Requires: git, a Rust toolchain (the workspace's pin is handed down to the
checkout, see ``pinned_channel``), and network access for the initial clone and
the crate downloads.
"""

from __future__ import annotations

import argparse
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
V8_CRATE = REPO_ROOT / "crates" / "v8"

DENO_REPO = os.environ.get("DENO_REPO", "https://github.com/denoland/deno.git")
DEFAULT_REPO = "https://github.com/denoland/deno.git"
# The v2.9.8 release commit (tag `v2.9.8`), the revision the embedding work is
# validated against.
DEFAULT_PIN = "fe7ed012d92c642fd8e5607ac5a45d517538b5c5"
CARGO = os.environ.get("CARGO", "cargo")


def log(message: str) -> None:
    print(f"build-deno: {message}", file=sys.stderr)


def die(message: str) -> None:
    log(message)
    sys.exit(1)


def capture(command: list[str]) -> str:
    return subprocess.run(
        command, check=True, capture_output=True, text=True
    ).stdout.strip()


def pinned_channel() -> str:
    """The workspace's Rust channel, which has to win over the checkout's own.

    Rustup resolves a toolchain from the nearest ``rust-toolchain.toml``, so a
    cargo run inside the checkout would build the engine with Deno's pin. That
    pin trails the engine's minimum (1.95 against the 1.97 Cranelift 0.137
    requires), and resolution fails before anything compiles, so the workspace
    channel is passed down as an override.
    """
    text = (REPO_ROOT / "rust-toolchain.toml").read_text(encoding="utf-8")
    match = re.search(r'^channel\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if match is None:
        die("no channel in the workspace rust-toolchain.toml")
    return match.group(1)


def cargo(
    deno_dir: Path,
    config: Path,
    args: list[str],
    stdout: int | None = None,
) -> None:
    command = [CARGO, "--config", str(config), *args]
    env = dict(os.environ, RUSTUP_TOOLCHAIN=pinned_channel())
    try:
        subprocess.run(command, cwd=deno_dir, check=True, env=env, stdout=stdout)
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            "Environment:\n"
            "  DENO_DIR, DENO_PIN, DENO_REPO, CARGO\n"
            "\n"
            "Anything after `--` is forwarded to cargo."
        ),
    )
    parser.add_argument(
        "--deno-dir",
        default=os.environ.get("DENO_DIR", str(REPO_ROOT / "deno")),
        help="checkout location (default: <repo>/deno)",
    )
    parser.add_argument(
        "--pin",
        default=os.environ.get("DENO_PIN", DEFAULT_PIN),
        help=f"commit or tag to build (default: {DEFAULT_PIN})",
    )
    parser.add_argument(
        "--fetch",
        action="store_true",
        help="fetch origin before checking out the pin",
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="build the dev profile (default: release)",
    )
    parser.add_argument(
        "--bin",
        default="deno",
        help="cargo package to build (default: deno)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="print the cargo invocation instead of running it",
    )
    return parser.parse_args(argv)


def ensure_checkout(deno_dir: Path, pin: str, fetch: bool) -> None:
    # A branch or short ref can be moved or repointed after review; only a
    # full commit id is a reproducible supply-chain input.
    if len(pin) != 40 or any(c not in "0123456789abcdef" for c in pin):
        die(f"pin must be a full 40-hex commit, got {pin!r}")
    if not (deno_dir / ".git").is_dir():
        log(f"cloning {DENO_REPO} into {deno_dir}")
        deno_dir.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", DENO_REPO, str(deno_dir)], check=True)

    if fetch:
        log("fetching origin")
        subprocess.run(
            ["git", "-C", str(deno_dir), "fetch", "--tags", "origin"], check=True
        )

    if capture(["git", "-C", str(deno_dir), "rev-parse", "HEAD"]) == pin:
        return

    # Moving the checkout: require a pristine tree so no local work is at risk.
    dirty = capture(
        ["git", "--no-optional-locks", "-C", str(deno_dir), "status", "--porcelain"]
    )
    if dirty:
        die(f"{deno_dir} has uncommitted changes; commit, stash, or pass another --deno-dir")

    log(f"checking out {pin}")
    subprocess.run(
        ["git", "-C", str(deno_dir), "checkout", "--detach", pin], check=True
    )


def write_patch_config() -> Path:
    """A temp cargo config redirecting crates.io `v8` to Slag's crate.

    The path is absolute and posix-form: absolute so it does not depend on the
    directory cargo runs in, and posix so it is a valid TOML basic string on
    Windows (backslashes would be escapes).
    """
    handle, name = tempfile.mkstemp(prefix="slag-v8-", suffix=".toml")
    os.close(handle)
    config = Path(name)
    config.write_text(
        f'[patch.crates-io]\nv8 = {{ path = "{V8_CRATE.as_posix()}" }}\n',
        encoding="utf-8",
    )
    return config


def bridge_version() -> str:
    """The version `crates/v8` declares, which is what a consumer must accept."""
    text = (V8_CRATE / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'^version = "([^"]+)"', text, re.MULTILINE)
    if match is None:
        die(f"missing a version in {V8_CRATE / 'Cargo.toml'}")
    return match.group(1)


def align_engine_requirement(deno_dir: Path, version: str) -> tuple[Path, str] | None:
    """Point the facade's `rusty_v8` requirement at `version`.

    Returns the manifest and its original text when it had to change, so the
    caller can put it back; `None` when the checkout already accepts the
    bridge (an empty tuple would be ambiguous with a failure).
    """
    path = deno_dir / "libs" / "deno_v8" / "Cargo.toml"
    if not path.is_file():
        die(f"missing {path}")
    text = path.read_text(encoding="utf-8")
    pattern = re.compile(r'(rusty_v8\s*=\s*\{[^}]*?version\s*=\s*)"([^"]+)"')
    updated, count = pattern.subn(lambda m: m.group(1) + '"' + version + '"', text)
    if count == 0:
        die(f"no rusty_v8 requirement found in {path}")
    if updated == text:
        return None
    log(f"engine requirement: {path.relative_to(deno_dir)} accepts {version}")
    path.write_text(updated, encoding="utf-8", newline="")
    return path, text


def pinned_cranelift() -> str:
    """The engine's pinned Cranelift version, from the JIT crate's manifest."""
    text = (REPO_ROOT / "crates" / "jit" / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'^cranelift-codegen = "=?([0-9.]+)"', text, re.MULTILINE)
    if match is None:
        die("no cranelift-codegen pin in crates/jit/Cargo.toml")
    return match.group(1)


def lock_needs_reconcile(lock_path: Path, version: str) -> bool:
    """Whether the lock still resolves `v8` from the registry, or at another
    version than the bridge's, or pins a Cranelift other than the engine's.

    A patched `v8` is a path dependency, so its lock entry has no `source`
    line; a registry one has `source = "registry+..."`. A path entry left at
    the previous bridge version would make `--locked` fail, because the facade
    now requires this one.

    The engine's `=x.y.z` Cranelift pin fails `--locked` the same way after an
    upgrade, and a checkout that already carries a reconciled lock is never
    re-examined by the `v8` check above, so the pin is compared too.
    """
    if not lock_path.is_file():
        return True
    text = lock_path.read_text(encoding="utf-8", errors="replace")
    match = re.search(
        r'\[\[package\]\]\nname = "v8"\n(.*?)(?=\n\[\[package\]\]|\Z)',
        text,
        re.DOTALL,
    )
    if match is None or "source = " in match.group(1):
        return True
    locked = re.search(r'^version = "([^"]+)"', match.group(1), re.MULTILINE)
    if locked is None or locked.group(1) != version:
        return True
    locked_cranelift = lock_versions(lock_path).get("cranelift-codegen", "").split(",")
    return pinned_cranelift() not in locked_cranelift


def lock_versions(lock_path: Path) -> dict[str, str]:
    """Package name to version from a `Cargo.lock` (duplicates comma-joined)."""
    if not lock_path.is_file():
        return {}
    versions: dict[str, list[str]] = {}
    text = lock_path.read_text(encoding="utf-8", errors="replace")
    for block in text.split("[[package]]"):
        name = re.search(r'^name = "([^"]+)"', block, re.MULTILINE)
        version = re.search(r'^version = "([^"]+)"', block, re.MULTILINE)
        if name and version:
            versions.setdefault(name.group(1), []).append(version.group(1))
    return {name: ",".join(sorted(found)) for name, found in versions.items()}


def log_lock_changes(before: dict[str, str], lock_path: Path) -> None:
    """Report what the full reconcile moved, so the bump is reviewable."""
    after = lock_versions(lock_path)
    changes: list[str] = []
    for name in sorted(set(before) | set(after)):
        old, new = before.get(name), after.get(name)
        if old == new:
            continue
        if old is None:
            changes.append(f"+{name} {new}")
        elif new is None:
            changes.append(f"-{name} {old}")
        else:
            changes.append(f"{name} {old} -> {new}")
    if not changes:
        log("Cargo.lock unchanged")
        return
    log(f"Cargo.lock: {len(changes)} package entries changed")
    for change in changes[:20]:
        log(f"  {change}")
    if len(changes) > 20:
        log(f"  ... and {len(changes) - 20} more")


def reconcile_lock(deno_dir: Path, config: Path) -> None:
    """Resolve the patched engine into the checkout's lock, minimally.

    A plain resolve adds the path `v8` package and its subtree and moves the
    entries the engine's own pins require, while keeping every committed
    version that still satisfies its requirement. That is what makes this
    survive a yank: deno's `deno_semver` requires `hipstr ^0.6`, that version
    is yanked, and a plain resolve keeps the locked copy while `cargo update`
    refuses to re-select it. The same property keeps `locked-tripwire` at its
    committed stub (a full update would move it to a published version that
    deliberately fails to compile).

    The reconcile still cannot smuggle in an unexpected graph: the build runs
    with `--locked`, so a resolve that had to move anything else fails there.
    """
    log("reconciling Cargo.lock for the patched engine (minimal resolve)")
    before = lock_versions(deno_dir / "Cargo.lock")
    cargo(
        deno_dir,
        config,
        ["metadata", "--format-version", "1"],
        stdout=subprocess.DEVNULL,
    )
    log_lock_changes(before, deno_dir / "Cargo.lock")


def main() -> None:
    argv = sys.argv[1:]
    extra: list[str] = []
    if "--" in argv:
        split = argv.index("--")
        extra = argv[split + 1 :]
        argv = argv[:split]
    args = parse_args(argv)

    if shutil.which("git") is None:
        die("git not found")
    if shutil.which(CARGO) is None:
        die("cargo not found (set CARGO)")
    if not (V8_CRATE / "Cargo.toml").is_file():
        die(f"missing {V8_CRATE / 'Cargo.toml'}")

    deno_dir = Path(args.deno_dir).resolve()
    if DENO_REPO != DEFAULT_REPO:
        log(f"warning: DENO_REPO overrides the default repository: {DENO_REPO}")
    ensure_checkout(deno_dir, args.pin, args.fetch)

    version = bridge_version()
    config = write_patch_config()
    restored = align_engine_requirement(deno_dir, version)
    try:
        log(f"engine: v8 {version} -> {V8_CRATE}")
        log(f"deno:   {args.pin} at {deno_dir}")

        build = ["build", "-p", args.bin, "--locked"]
        profile = "debug"
        if not args.debug:
            build.append("--release")
            profile = "release"
        build += extra

        reconcile = lock_needs_reconcile(deno_dir / "Cargo.lock", version)

        if args.dry_run:
            if reconcile:
                log("(Cargo.lock would be reconciled first)")
            log(" ".join(shlex.quote(part) for part in [CARGO, "--config", str(config), *build]))
            return

        if reconcile:
            reconcile_lock(deno_dir, config)

        log(f"building {args.bin} ({profile}; first build compiles the whole workspace)")
        cargo(deno_dir, config, build)

        executable = ".exe" if os.name == "nt" else ""
        log(f"built {deno_dir / 'target' / profile / (args.bin + executable)}")
    finally:
        config.unlink(missing_ok=True)
        if restored is not None:
            path, text = restored
            path.write_text(text, encoding="utf-8", newline="")


if __name__ == "__main__":
    main()
