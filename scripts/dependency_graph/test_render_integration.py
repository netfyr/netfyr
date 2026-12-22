"""Requires mmdc, a browser, prlimit and Graphviz."""

import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET
from base64 import b64decode, b64encode
from contextlib import nullcontext
from hashlib import sha256
from html import escape
from io import StringIO
from pathlib import Path
from unittest.mock import patch

import bot
import generate
import render
from test_render import fixture


SVG_URL = "https://github.com/example/project/actions/runs/57/artifacts/381"
JSON_URL = "https://github.com/example/project/actions/runs/57/artifacts/382"
HTML_URL = "https://github.com/example/project/actions/runs/57/artifacts/383"


class RendererIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.output = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def svg(self):
        return ET.parse(self.output / "graph.svg")

    def data(self):
        return json.loads((self.output / "graph.json").read_bytes())

    def message(self, graph, view):
        out = StringIO()
        with patch("generate.analyze", return_value=json.dumps(graph).encode()):
            generate.generate(Path("source"), "app", view, self.output, out)
        outputs = dict(line.split("=", 1) for line in out.getvalue().splitlines())
        if outputs.get("download") == "true":
            outputs.update({"svg-url": SVG_URL, "json-url": JSON_URL})
        if outputs.get("preview") == "true":
            outputs["html-url"] = HTML_URL
        return bot.graph_message({"kind": "graph"}, {"result": "success", "outputs": outputs})

    def test_labels_are_text_and_full_preserves_all_edges(self):
        graph = fixture()
        label = r'@team https://example.org "]; click n0 "x" &lt; <script> \N ```'
        graph["nodes"][0]["label"] = label
        # Keep the SVG from the inline check so we can inspect the rendered text.
        with patch("render.TemporaryDirectory", return_value=nullcontext(self.output)):
            inline = self.message(graph, "items")
        self.assertTrue(inline.startswith("```mermaid"))
        self.assertEqual(inline.count("```"), 2)
        self.assertNotIn("@team", inline)
        self.assertNotIn("https://", inline)
        mermaid = ET.parse(self.output / "check.svg")
        self.assertIn(label, "".join(mermaid.getroot().itertext()))

        # Draw both directions when an owned item references its owner.
        graph["edges"].append(dict(source=4, target=1, kind="uses"))
        with patch("bot.downloads", return_value="Download") as downloads:
            self.assertEqual(self.message(graph, "full"), "Download")
            downloads.assert_called_once_with(SVG_URL, JSON_URL, HTML_URL)
        self.assertEqual(self.data(), graph)
        svg = self.svg()
        html = (self.output / "graph.html").read_text(encoding="utf-8")
        files = ("netfyrsans-Regular.woff2", "netfyrmono-Regular.woff2")
        fonts = [(render.FONT_DIR / name).read_bytes() for name in files]
        license_text = (render.FONT_DIR / "OFL.txt").read_text(encoding="utf-8")
        self.assertIn("font-src data:", html)
        self.assertIn(license_text, html)
        self.assertEqual(svg.findtext(".//{*}metadata[@id='font-license']"), license_text)
        for text in (html, svg.findtext(".//{*}style")):
            faces = re.findall(r"data:font/woff2;base64,([^\)]+)", text)
            self.assertEqual([b64decode(face, validate=True) for face in faces], fonts)
        self.assertIn("netfyr mono", {text.get("font-family") for text in svg.findall(".//{*}text")})
        drawing, = re.findall(r"<svg\b.*?</svg>", html, re.S)
        viewer_svg = ET.fromstring(drawing)
        data, = re.findall(r'<script id="graph-data" type="application/json">(.*?)</script>', html, re.S)
        self.assertEqual(json.loads(data), graph)
        script, = re.findall(r"<script>(.*?)</script>", html, re.S)
        digest = b64encode(sha256(script.encode()).digest()).decode("ascii")
        self.assertIn(f"script-src 'sha256-{digest}'", html)
        self.assertEqual({element.get("id") for element in viewer_svg.findall('.//*[@class="node"]')},
                         {f"node-{node['id']}" for node in graph["nodes"]})
        self.assertEqual(
            {element.get("id"): element.findtext("{*}title") for element in viewer_svg.findall('.//*[@class="edge"]')},
            {f"edge-{i}": f"n{edge['source']}->n{edge['target']}" for i, edge in enumerate(graph["edges"])},
        )
        self.assertEqual(len(svg.findall('.//*[@class="edge"]')), len(graph["edges"]))
        texts = [node.text for node in svg.findall(".//{*}text")]
        self.assertIn(label, texts)
        self.assertIn("app::unused", texts)
        self.assertIn("Solid arrows show dependencies. Dashed arrows show ownership.", texts)
        for i, edge in enumerate(graph["edges"]):
            path = svg.find(f'.//*[@id="edge-{i}"]/{{*}}path')
            self.assertEqual(path.get("stroke-dasharray") is not None, edge["kind"] == "owns")
        for diagram in (mermaid, svg, viewer_svg):
            self.assertFalse(diagram.findall(".//{*}script"))
            self.assertFalse(diagram.findall(".//{*}a"))

    @patch("render.svg_page", side_effect=ValueError)
    def test_svg_and_data_available_when_preview_is_unavailable(self, preview):
        with patch("bot.downloads", return_value="Download") as downloads:
            self.assertEqual(self.message(fixture(), "full"), "Download")
        downloads.assert_called_once_with(SVG_URL, JSON_URL, "")
        self.assertTrue((self.output / "graph.svg").is_file())
        self.assertTrue((self.output / "graph.json").is_file())
        self.assertFalse((self.output / "graph.html").exists())

    def probe_viewer(self, script):
        browser = (os.environ.get("PUPPETEER_EXECUTABLE_PATH")
                   or shutil.which("chromium") or shutil.which("google-chrome"))
        self.assertTrue(browser, "Set PUPPETEER_EXECUTABLE_PATH to Chrome or Chromium")
        render.render(json.dumps(fixture()).encode(), "full", self.output)
        viewer = (self.output / "graph.html").read_text(encoding="utf-8")
        # Drive the rendered page from outside its script policy.
        probe = self.output / "probe.html"
        probe.write_text('<!doctype html><meta charset="utf-8">'
                         f'<iframe width="800" height="800" srcdoc="{escape(viewer)}"></iframe>' + """
            <script>
            window.onload = () => {
              const page = document.querySelector("iframe").contentDocument;
              const viewport = page.getElementById("viewport");
              const svg = viewport.querySelector("svg");
              """ + script + """
            };
            </script>""", encoding="utf-8")
        result = subprocess.run(
            [browser, "--headless", f"--user-data-dir={self.output / 'profile'}",
             "--dump-dom", probe.as_uri()], check=True, timeout=30, capture_output=True, text=True,
        )
        match = re.search(r"<body>(\{.*?\})</body>", result.stdout)
        self.assertIsNotNone(match, "The viewer did not report its state")
        return json.loads(match[1])

    def test_minimap_tracks_zoom_and_keyboard_pan(self):
        view = self.probe_viewer("""
              const map = page.getElementById("map");
              const frame = page.getElementById("map-frame");
              for (let i = 0; i < 5; i++) page.getElementById("zoom-in").click();
              viewport.scrollTo(0, 0);
              map.dispatchEvent(new KeyboardEvent("keydown", {key: "ArrowRight"}));
              viewport.dispatchEvent(new Event("scroll"));
              const area = map.getBoundingClientRect();
              const box = frame.getBoundingClientRect();
              const scale = area.width / svg.getBoundingClientRect().width;
              document.body.textContent = JSON.stringify({
                width: box.width, expected: scale * viewport.clientWidth,
                offset: box.left - area.left, scroll: viewport.scrollLeft
              });
        """)
        self.assertGreater(view["scroll"], 0)
        self.assertGreater(view["width"], 0)
        self.assertAlmostEqual(view["width"], view["expected"], delta=1)
        self.assertAlmostEqual(view["offset"], view["width"] / 2, delta=1)

    def test_hub_selection_counts_parallel_edges_and_keeps_text_readable(self):
        view = self.probe_viewer("""
              const label = page.querySelector("#node-1 text");
              const color = () => page.defaultView.getComputedStyle(label).fill;
              const initial = color();
              label.dispatchEvent(new MouseEvent("click", {bubbles: true}));
              const selected = color();
              const status = page.getElementById("status").textContent;
              viewport.click();
              document.body.textContent = JSON.stringify({initial, selected, status, cleared: color()});
        """)
        self.assertEqual(view["status"], "app::run (3 neighbors, 4 edges)")
        self.assertNotEqual(view["initial"], view["selected"])
        self.assertEqual(view["cleared"], view["initial"])

    def test_background_click_clears_path_and_restores_initial_view(self):
        view = self.probe_viewer("""
              const mode = page.getElementById("mode");
              mode.value = "path";
              mode.dispatchEvent(new Event("change"));
              const click = element => element.dispatchEvent(new MouseEvent("click", {bubbles: true}));
              const state = () => ({
                start: page.getElementById("start").value, end: page.getElementById("end").value,
                marked: svg.querySelectorAll(".highlighted, .anchor").length,
                width: svg.clientWidth, left: viewport.scrollLeft, top: viewport.scrollTop,
                minimapHidden: page.getElementById("minimap").hidden
              });
              const initial = state();
              click(page.querySelector("#node-1 polygon"));
              click(page.querySelector("#node-3 text"));
              for (let i = 0; i < 5; i++) page.getElementById("zoom-in").click();
              viewport.scrollTo(100, 100);
              viewport.dispatchEvent(new Event("scroll"));
              const selected = state();
              click(svg.querySelector("g.graph > polygon"));
              const cleared = state();
              page.getElementById("zoom-in").click();
              viewport.click();
              document.body.textContent = JSON.stringify({initial, selected, cleared, reset: state()});
        """)
        self.assertEqual(view["selected"]["start"], "app::run")
        self.assertEqual(view["selected"]["end"], "lib::io::send")
        self.assertGreater(view["selected"]["marked"], 0)
        self.assertGreater(view["selected"]["left"], 0)
        self.assertEqual(view["cleared"], view["initial"])
        self.assertEqual(view["reset"], view["initial"])

    def test_oversized_view_still_has_every_dependency(self):
        count = render.INLINE_NODES + 1
        graph = {
            "nodes": [dict(id=i, module=f"m{i}", label=f"m{i}::run") for i in range(count)],
            "edges": [dict(source=0, target=i, kind="uses") for i in range(1, count)],
        }
        self.assertEqual(render.render(json.dumps(graph).encode(), "modules", self.output), "")
        self.assertEqual(len(self.data()["edges"]), count - 1)
        self.assertEqual(len(self.svg().findall('.//*[@class="node"]')), count)

    def test_full_ranks_hubs_by_distinct_neighbors_in_both_directions(self):
        graph = {
            "nodes": [dict(id=i, module="app", label=f"item{i}") for i in reversed(range(8))],
            "edges": [
                *(dict(source=i, target=6, kind="uses") for i in range(5)),
                *(dict(source=5, target=i, kind="owns") for i in range(4)),
                *(dict(source=0, target=5, kind="uses") for _ in range(6)),
                dict(source=0, target=0, kind="uses"),
            ],
        }
        render.render(json.dumps(graph).encode(), "full", self.output)
        self.assertEqual(self.data(), graph)
        svg = self.svg()
        self.assertEqual(len(svg.findall('.//*[@class="edge"]')), len(graph["edges"]))
        boxes = {}
        for node in svg.findall('.//*[@class="node"]'):
            points = node.find("{*}polygon").get("points").split()
            xs, ys = zip(*(map(float, point.split(",")) for point in points))
            boxes[node.get("id")] = (min(xs), min(ys), max(xs), max(ys))
        self.assertEqual(len(boxes), 8)
        first, second = boxes.pop("node-6"), boxes.pop("node-5")
        self.assertEqual(first[1], second[1])
        self.assertLess(first[2], second[0])
        self.assertTrue(all(box[1] > first[3] for box in boxes.values()))

    @patch("render._renders", return_value=False)
    def test_failed_inline_check_downloads_grouped_items(self, check):
        render.render(json.dumps(fixture()).encode(), "items", self.output)
        check.assert_called_once()
        self.assertEqual(len(self.data()["edges"]), 3)
        self.assertEqual(len(self.svg().findall('.//*[@class="cluster"]')), 2)

    def test_full_with_only_ownership_still_has_a_download(self):
        graph = fixture()
        graph["edges"] = [graph["edges"][-1]]
        with patch("bot.downloads", return_value="Download"):
            message = self.message(graph, "full")
        self.assertIn("no dependency edges", message)
        self.assertIn("Download", message)
        self.assertEqual(self.data(), graph)
        self.assertEqual(len(self.svg().findall('.//*[@class="edge"]')), 1)
