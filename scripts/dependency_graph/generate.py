import json
import os
import subprocess
from pathlib import Path
from uuid import uuid4

from render import MAX_JSON, RenderError, render


def analyze(source, package):
    # Never let PR output reach runner commands, logs or environment files.
    name = f"dependency-graph-{uuid4().hex}"
    args = [
        "docker", "run", "--rm", "--name", name, "--pull=never", "--log-driver=none", "--read-only",
        "--cap-drop=ALL", "--security-opt=no-new-privileges", "--pids-limit=512",
        "--memory=5g", "--tmpfs=/tmp:rw,exec,nosuid,nodev,size=2g",
        "--mount", f"type=bind,src={source.absolute()},dst=/source,readonly",
        "dependency-graph", package,
    ]
    with subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as process:
        try:
            # Bound only the data crossing the pipe. Cargo can produce larger
            # intermediate files inside the container's private tmpfs.
            raw = subprocess.check_output(
                ["head", "-c", str(MAX_JSON + 1)], stdin=process.stdout, timeout=480,
            )
            if len(raw) > MAX_JSON:
                raise RenderError("The graph data exceeds 4 MiB.")
            if process.wait(timeout=5):
                raise RenderError("The analyzer failed or reached its resource limit.")
            return raw
        except subprocess.TimeoutExpired:
            raise RenderError("Analysis timed out after 8 minutes.") from None
        finally:
            if process.poll() is None:
                process.kill()
                subprocess.run(["docker", "rm", "-f", name], timeout=15, stderr=subprocess.DEVNULL)


def generate(source, package, view, directory, out):
    try:
        message = render(analyze(source, package), view, directory)
        if (directory / "graph.svg").is_file():
            print("download=true", file=out)
        if (directory / "graph.html").is_file():
            print("preview=true", file=out)
    except RenderError as error:
        message = str(error)
    print(f"message={json.dumps(message)}", file=out)


if __name__ == "__main__":
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        generate(Path("source"), os.environ["PACKAGE"], os.environ["VIEW"], Path("download"), out)
