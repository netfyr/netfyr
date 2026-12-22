"""Validate the untrusted analyzer result before building either presentation."""

import json
import math
import os
import re
import subprocess
import xml.etree.ElementTree as ET
from base64 import b64encode
from collections import Counter
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from xml.sax.saxutils import escape

MAX_JSON = 4 * 1024 * 1024
MAX_SVG = 32 * 1024 * 1024
MAX_NODES = 8000
MAX_EDGES = 24000
INLINE_NODES = 30
INLINE_EDGES = 50
INLINE_BYTES = 8192
FONT_DIR = Path(__file__).resolve().with_name("fonts")
SVG_NS = "http://www.w3.org/2000/svg"
SVG_ATTRS = {
    "svg": {"width", "height", "viewBox"},
    "g": {"id", "class", "transform"},
    "title": set(),
    "text": {"x", "y", "text-anchor", "font-family", "font-size", "fill",
             "{http://www.w3.org/XML/1998/namespace}space"},
    "polygon": {"points", "fill", "stroke", "stroke-width"},
    "path": {"d", "fill", "stroke", "stroke-width", "stroke-dasharray"},
    "polyline": {"points", "fill", "stroke", "stroke-width"},
}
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


def _full_layout(graph):
    """Rank by distinct neighbors without changing the directed multigraph."""
    neighbors = {node["id"]: set() for node in graph["nodes"]}
    for edge in graph["edges"]:
        a, b = edge["source"], edge["target"]
        if a != b:
            neighbors[a].add(b)
            neighbors[b].add(a)

    degree = {i: len(adjacent) for i, adjacent in neighbors.items()}
    ranked = sorted(graph["nodes"], key=lambda n: (-degree[n["id"]], n["label"], n["id"]))
    # Allow about six rows per column for wide Rust paths.
    count = max(2, math.ceil(math.sqrt(len(ranked) / 6)))
    columns = [[] for _ in range(count)]
    placed = {}
    for start in range(0, len(ranked), count):
        # Keep the first row in rank order. In later rows prefer the free
        # column with the most neighbors above it to shorten connections.
        free = list(range(count))
        for node in ranked[start:start + count]:
            i = node["id"]
            votes = Counter(placed[n] for n in neighbors[i] if n in placed)
            column = max(free, key=votes.__getitem__)
            free.remove(column)
            columns[column].append(node)
            placed[i] = column

    # Keep tied nodes alike and avoid emphasizing a whole regular graph.
    peak = max(degree.values(), default=0)
    floor = min(degree.values(), default=0)
    primary = max(3, floor + 1, peak / 2)
    secondary = max(3, floor + 1, peak / 4)
    styles = {}
    left = 0
    for column in columns:
        width = 0
        for node in column:
            i = node["id"]
            if degree[i] >= primary:
                size, style = 20, 'height=.86, fillcolor="#204e73", color="#204e73", fontcolor="white"'
            elif degree[i] >= secondary:
                size, style = 15, 'height=.65, fillcolor="#dfedf8", color="#376891"'
            else:
                size, style = 12, 'fillcolor="white", color="#758798"'
            styles[i] = f', fontsize={size}, {style}'
            # Estimate the text width in points for netfyr mono. Graphviz
            # expands the spacing if fallback glyphs need more room.
            width = max(width, len(node["label"]) * size * .6 + 112)
        for row, node in enumerate(column):
            # Exactly collinear box corners can break Graphviz's edge router.
            x = left + width / 2 + row * .01
            styles[node["id"]] += f', pos="{x:.2f},{-row * 84}"'
        left += width
    return styles


def _dot(graph, view):
    # Printable strings only. Escape DOT quotes and backslashes as well as
    # ampersands, since Graphviz interprets character entities inside labels.
    def quote(text):
        return json.dumps(text.replace("&", "&amp;"), ensure_ascii=False)

    lines = [
        "digraph {",
        'graph [fontname="netfyr sans"]',
        'node [shape=box, fontname="netfyr mono", fontsize=12, margin="0.16,0.085", height=0.56]',
        'edge [fontname="netfyr sans", fontsize=10, color="#285985"]',
    ]
    layout = {}
    if view == "full":
        layout = _full_layout(graph)
        lines.append('graph [overlap=scale, outputorder=edgesfirst, sep="+6"]')
        lines.append('node [style=filled, fontcolor="#213549"]')
        lines.append('edge [color="#8ba7bf", arrowsize=.7]')
        if graph["edges"]:
            lines.append('graph [label="Solid arrows show dependencies. Dashed arrows show ownership.",'
                         ' labelloc=t, labeljust=l]')
    else:
        lines.append("graph [rankdir=LR]")
    for index, (group, nodes) in enumerate(_groups(graph, view)):
        if group:
            lines.append(f'subgraph cluster_{index} {{ label={quote(group)}; fontname="netfyr sans"')
        for i, label in nodes:
            lines.append(f'n{i} [id="node-{i}", label={quote(label)}{layout.get(i, "")}]')
        if group:
            lines.append("}")
    for i, e in enumerate(graph["edges"]):
        style = ', style=dashed, color="#666666"' if e["kind"] == "owns" else ""
        lines.append(f'n{e["source"]} -> n{e["target"]} [id="edge-{i}"{style}]')
    lines.append("}")
    return "\n".join(lines)


def _draw(graph, view, svg, limit):
    source = _dot(graph, view).encode()

    def draw(*layout, timeout):
        subprocess.run(
            ["prlimit", f"--fsize={limit}", "--as=1073741824", "--core=0", *layout, "-Tsvg", "-o", svg],
            env=dict(os.environ, FONTCONFIG_FILE=str(FONT_DIR / "fonts.conf")),
            input=source, check=True, timeout=timeout,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )

    if view != "full":
        draw("dot", timeout=60)
        return

    # Reserve part of the same 60 seconds for straight edges if routing
    # around every label fails or takes too long on a dense graph.
    try:
        draw("neato", "-n", "-Gsplines=polyline", timeout=50)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
        draw("neato", "-n", "-Gsplines=line", timeout=10)


def _font_faces():
    faces = []
    for family, filename in (("netfyr sans", "netfyrsans-Regular.woff2"), ("netfyr mono", "netfyrmono-Regular.woff2")):
        font = b64encode((FONT_DIR / filename).read_bytes()).decode("ascii")
        faces.append(f'@font-face {{ font-family: "{family}"; src: url(data:font/woff2;base64,{font}) format("woff2"); }}')
    return "\n".join(faces)


def svg_page(svg: bytes, data: bytes, fonts: str, font_license: str) -> str:
    """Embed only the drawing elements that the fixed DOT renderer emits."""
    root = ET.fromstring(svg)
    if root.tag != f"{{{SVG_NS}}}svg":
        raise ValueError("Invalid diagram root")
    for element in root.iter():
        tag = element.tag.removeprefix(f"{{{SVG_NS}}}")
        if (element.tag == tag or tag not in SVG_ATTRS
                or not element.attrib.keys() <= SVG_ATTRS[tag]):
            raise ValueError("Unexpected diagram markup")
        for color in ("stroke", "fill"):
            if color in element.attrib and not re.fullmatch(r"[a-zA-Z]+|#[0-9a-fA-F]{3,8}", element.get(color)):
                raise ValueError("Unexpected diagram color")
        element.tag = tag
    root.set("xmlns", SVG_NS)
    root.set("aria-label", "Dependency graph")

    template = Path(__file__).with_name("viewer.html").read_text(encoding="utf-8")
    script = Path(__file__).with_name("viewer.js").read_text(encoding="utf-8")
    fields = {
        "SCRIPT_HASH": b64encode(sha256(script.encode()).digest()).decode("ascii"),
        "SCRIPT": script,
        "SVG": ET.tostring(root, encoding="unicode"),
        "DATA": data.decode("utf-8").replace("<", "\\u003c"),
        "FONTS": fonts,
        "FONT_LICENSE": font_license,
    }
    return re.sub(r"@@([A-Z_]+)@@", lambda field: fields[field[1]], template)


def render(raw: bytes, view: str, output_dir: Path) -> str:
    """Return reply Markdown and create the diagram files for artifact replies."""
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
        # Only expose downloads once Graphviz has finished and the data is available.
        with TemporaryDirectory(dir=output_dir) as tmp:
            svg = Path(tmp) / "graph.svg"
            fonts = _font_faces()
            font_license = (FONT_DIR / "OFL.txt").read_text(encoding="utf-8")
            svg_fonts = (f"<style>{fonts}\nsvg {{ font-synthesis: none; }}</style>"
                         f'<metadata id="font-license">{escape(font_license)}</metadata>').encode()
            _draw(graph, view, svg, MAX_SVG - len(svg_fonts))
            drawing = svg.read_bytes()
            try:
                preview = svg_page(drawing, data, fonts, font_license)
                (output_dir / "graph.html").write_text(preview, encoding="utf-8")
            except (OSError, ET.ParseError, ValueError):
                (output_dir / "graph.html").unlink(missing_ok=True)
            (output_dir / "graph.json").write_bytes(data)
            svg.write_bytes(drawing.replace(b"</svg>", svg_fonts + b"</svg>", 1))
            svg.rename(output_dir / "graph.svg")
    except subprocess.TimeoutExpired:
        raise RenderError("Rendering took longer than 60 seconds.") from None
    except (OSError, subprocess.SubprocessError):
        raise RenderError("The diagram could not be rendered within the generation limits.") from None
    return message
