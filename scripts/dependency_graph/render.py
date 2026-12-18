"""Validate the untrusted analyzer result before building either presentation."""

import json
import re
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

MAX_JSON = 4 * 1024 * 1024
MAX_SVG = 32 * 1024 * 1024
MAX_NODES = 8000
MAX_EDGES = 24000
INLINE_NODES = 30
INLINE_EDGES = 50
INLINE_BYTES = 8192
ERRORS = {
    "package": "No workspace package has this name.",
    "library": "This package has no library target.",
    "lockfile": "The workspace needs a committed Cargo.lock.",
    "analysis": "Could not analyze the library. Check that it builds with the locked dependencies.",
    "limit": "Analyzer output exceeded the size limit.",
}


class RenderError(ValueError):
    """A fixed message safe to include in a PR comment."""


def _object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate key")
    return obj


def _load(raw):
    def fields(obj, names):
        if not isinstance(obj, dict) or obj.keys() != names:
            raise ValueError("unexpected fields")

    if len(raw) > MAX_JSON:
        raise RenderError("The graph data exceeds 4 MiB.")
    try:
        graph = json.loads(raw.decode("utf-8"), object_pairs_hook=_object)
        if isinstance(graph, dict) and graph.keys() == {"error"} and isinstance(graph["error"], str):
            if graph["error"] in ERRORS:
                raise RenderError(ERRORS[graph["error"]])
        fields(graph, {"nodes", "edges"})
        nodes, edges = graph["nodes"], graph["edges"]
        if not isinstance(nodes, list) or not isinstance(edges, list):
            raise ValueError("invalid graph")
        if len(nodes) > MAX_NODES or len(edges) > MAX_EDGES:
            raise RenderError("The graph exceeds the node or edge limit.")
        ids = set()
        for node in nodes:
            fields(node, {"id", "label", "module"})
            i = node["id"]
            if type(i) is not int or not 0 <= i < 2**32 or i in ids:
                raise ValueError("invalid node id")
            ids.add(i)
            for text in (node["label"], node["module"]):
                if not isinstance(text, str) or not text.strip() or not text.isprintable():
                    raise ValueError("invalid label")
                if len(text) > 512:
                    raise RenderError("A graph label exceeds 512 characters.")
        for edge in edges:
            fields(edge, {"source", "target", "kind"})
            if edge["kind"] not in ("uses", "owns"):
                raise ValueError("unknown edge kind")
            for i in (edge["source"], edge["target"]):
                if type(i) is not int or i not in ids:
                    raise ValueError("invalid endpoint")
    except RenderError:
        raise
    except (ValueError, RecursionError):
        raise RenderError("The analyzer returned invalid graph data.") from None
    return graph


def _project(graph, view):
    if view == "full":
        return graph
    nodes = {n["id"]: n for n in graph["nodes"]}
    pairs = {(e["source"], e["target"]) for e in graph["edges"] if e["kind"] == "uses"}
    if view == "modules":
        modules = sorted({n["module"] for n in nodes.values()})
        ids = {m: i for i, m in enumerate(modules)}
        owner = {i: ids[n["module"]] for i, n in nodes.items()}
        pairs = {(owner[a], owner[b]) for a, b in pairs if owner[a] != owner[b]}
        nodes = {i: dict(id=i, label=m, module=m) for m, i in ids.items()}
    connected = {i for pair in pairs for i in pair}
    return {
        "nodes": [nodes[i] for i in sorted(connected)],
        "edges": [dict(source=a, target=b, kind="uses") for a, b in sorted(pairs)],
    }


def _groups(graph, view):
    groups = {}
    for node in graph["nodes"]:
        group = node["module"] if view == "items" else None
        label = node["label"]
        if group:
            label = label.removeprefix(group + "::") or label
        groups.setdefault(group, []).append((node["id"], label))
    return groups.items()


def _mermaid(graph, view):
    # Numeric entities keep quotes, mentions, markup and directives out of syntax.
    def quote(text):
        return re.sub(r"[^\w :]", lambda m: f"#{ord(m[0])};", text)

    lines = ["flowchart LR"]
    for index, (group, nodes) in enumerate(_groups(graph, view)):
        if group:
            lines.append(f'  subgraph m{index} ["{quote(group)}"]')
        for i, label in nodes:
            lines.append(f'  n{i}["{quote(label)}"]')
        if group:
            lines.append("  end")
    for e in graph["edges"]:
        lines.append(f'  n{e["source"]} --> n{e["target"]}')
    return "\n".join(lines)


def _renders(source):
    with TemporaryDirectory() as directory:
        output = Path(directory) / "check.svg"
        try:
            subprocess.run(
                ["mmdc", "-i", "-", "-o", output],
                input=source.encode(), check=True, timeout=20,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            return output.stat().st_size > 0
        except (OSError, subprocess.SubprocessError):
            return False


def _dot(graph, view):
    # Printable strings only. Escape DOT quotes and backslashes as well as
    # ampersands, since Graphviz interprets character entities inside labels.
    def quote(text):
        return json.dumps(text.replace("&", "&amp;"), ensure_ascii=False)

    lines = [
        "digraph {",
        'graph [rankdir=LR, fontname="sans-serif"]',
        'node [shape=box, fontname="monospace", fontsize=12]',
        'edge [fontname="sans-serif", fontsize=10, color="#285985"]',
    ]
    for index, (group, nodes) in enumerate(_groups(graph, view)):
        if group:
            lines.append(f"subgraph cluster_{index} {{ label={quote(group)}")
        for i, label in nodes:
            lines.append(f"n{i} [label={quote(label)}]")
        if group:
            lines.append("}")
    styles = {
        "owns": '[label="owns", style=dashed, color="#666666"]',
        "uses": '[label="uses"]',
    }
    for e in graph["edges"]:
        style = styles[e["kind"]] if view == "full" else ""
        lines.append(f'n{e["source"]} -> n{e["target"]} {style}')
    lines.append("}")
    return "\n".join(lines)


def render(raw: bytes, view: str, output_dir: Path) -> str:
    """Return reply Markdown and create graph.svg and graph.json for downloads."""
    if view not in ("modules", "items", "full"):
        raise RenderError("Unknown graph view.")
    graph = _project(_load(raw), view)
    nodes, edges = graph["nodes"], graph["edges"]
    message = ""
    if not any(e["kind"] == "uses" for e in edges):
        message = "This view has no dependency edges."
        if view != "full":
            return message
    if view != "full" and len(nodes) <= INLINE_NODES and len(edges) <= INLINE_EDGES:
        source = _mermaid(graph, view)
        if len(source.encode()) <= INLINE_BYTES and _renders(source):
            return f"```mermaid\n{source}\n```"

    data = json.dumps(graph, ensure_ascii=False, separators=(",", ":")).encode()
    if len(data) > MAX_JSON:
        raise RenderError("The graph data exceeds 4 MiB.")
    try:
        output_dir.mkdir(exist_ok=True)
        # A timeout or a size limit may leave an incomplete file. Only expose a
        # download once Graphviz has finished and both files are available.
        with TemporaryDirectory(dir=output_dir) as tmp:
            svg = Path(tmp) / "graph.svg"
            subprocess.run(
                [
                    "prlimit", f"--fsize={MAX_SVG}", "--as=1073741824",
                    "dot", "-Tsvg", "-o", svg,
                ],
                input=_dot(graph, view).encode(), check=True, timeout=60,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            (output_dir / "graph.json").write_bytes(data)
            svg.rename(output_dir / "graph.svg")
    except subprocess.TimeoutExpired:
        raise RenderError("Rendering took longer than 60 seconds.") from None
    except (OSError, subprocess.SubprocessError):
        raise RenderError("The diagram could not be rendered within the generation limits.") from None
    return message
