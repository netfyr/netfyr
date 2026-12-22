import json
import os
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

TARGET = "x86_64-unknown-linux-gnu"
MAX_OUTPUT = 8 * 1024 * 1024
LIB_KINDS = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}

# Replay the locked metadata and library build for rust-analyzer. Its separate
# queries in the standard library source tree still need to go to Cargo.
CARGO_PROXY = """#!/bin/sh
if [ "$PWD" = "$GRAPH_ROOT" ]; then
    case "$1" in
        metadata|check) exec cat "$GRAPH_DIR/$1" ;;
    esac
fi
exec cargo "$@"
"""


def run(*command, **kwargs):
    with subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, **kwargs
    ) as process:
        data = process.stdout.read(MAX_OUTPUT + 1)
        if len(data) > MAX_OUTPUT:
            process.kill()
            raise OverflowError()
        if process.wait():
            raise subprocess.CalledProcessError(process.returncode, command)
        return data.decode("utf-8")


def analyze(name):
    lock = Path("Cargo.lock")
    if not lock.is_file() or lock.is_symlink():
        return {"error": "lockfile"}

    env = dict(os.environ, CARGO_RESOLVER_LOCKFILE_PATH=str(lock.absolute()))
    metadata_args = ("cargo", "metadata", "--format-version=1", "--locked")
    workspace = json.loads(run(*metadata_args, "--no-deps", env=env))
    package = next((
        p for p in workspace["packages"]
        if p["name"] == name and p["id"] in workspace["workspace_members"]
    ), None)
    if not package:
        return {"error": "package"}
    if not any(LIB_KINDS.intersection(t["kind"]) for t in package["targets"]):
        return {"error": "library"}

    # cargo-modules resolves the whole workspace, even with --manifest-path.
    # Use the locked library build's features and build script output so that
    # other members cannot activate additional features on the requested crate.
    target = ("--lib", "--target", TARGET)
    metadata = json.loads(run(*metadata_args, "--filter-platform", TARGET, env=env))
    check = run(
        "cargo", "check", "--locked", "--message-format=json",
        "--package", package["id"], *target, env=env,
    )
    features = {}
    for line in check.splitlines():
        event = json.loads(line)
        if event["reason"] == "compiler-artifact":
            features[event["package_id"]] = event["features"]
    for node in metadata["resolve"]["nodes"]:
        if node["id"] in features:
            node["features"] = features[node["id"]]

    with TemporaryDirectory() as directory:
        path = Path(directory)
        (path / "metadata").write_text(json.dumps(metadata))
        (path / "check").write_text(check)
        cargo = path / "cargo"
        cargo.write_text(CARGO_PROXY)
        cargo.chmod(0o700)
        env = dict(os.environ, CARGO=str(cargo), GRAPH_DIR=directory, GRAPH_ROOT=os.getcwd())
        return run("cargo-modules", "dependencies", f"--package={name}", *target, env=env)


if __name__ == "__main__":
    try:
        result = analyze(sys.argv[1])
    except OverflowError:
        result = {"error": "limit"}
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError, TypeError):
        result = {"error": "analysis"}
    print(result if isinstance(result, str) else json.dumps(result))
