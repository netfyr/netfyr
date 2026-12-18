"""Requires mmdc, a browser, prlimit and Graphviz."""

import json
import tempfile
import unittest
import xml.etree.ElementTree as ET
from contextlib import nullcontext
from io import StringIO
from pathlib import Path
from unittest.mock import patch

import bot
import generate
import render
from test_render import fixture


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

        with patch("bot.download", return_value="Download") as download:
            self.assertEqual(self.message(graph, "full"), "Download")
            download.assert_called_once()
        self.assertEqual(self.data(), graph)
        svg = self.svg()
        self.assertEqual(len(svg.findall('.//*[@class="edge"]')), len(graph["edges"]))
        texts = [node.text for node in svg.findall(".//{*}text")]
        self.assertIn(label, texts)
        self.assertIn("app::unused", texts)
        self.assertIn("owns", texts)
        self.assertIn("uses", texts)
        for diagram in (mermaid, svg):
            self.assertFalse(diagram.findall(".//{*}script"))
            self.assertFalse(diagram.findall(".//{*}a"))

    def test_oversized_view_still_has_every_dependency(self):
        count = render.INLINE_NODES + 1
        graph = {
            "nodes": [dict(id=i, module=f"m{i}", label=f"m{i}::run") for i in range(count)],
            "edges": [dict(source=0, target=i, kind="uses") for i in range(1, count)],
        }
        self.assertEqual(render.render(json.dumps(graph).encode(), "modules", self.output), "")
        self.assertEqual(len(self.data()["edges"]), count - 1)
        self.assertEqual(len(self.svg().findall('.//*[@class="node"]')), count)

    @patch("render._renders", return_value=False)
    def test_failed_inline_check_downloads_grouped_items(self, check):
        render.render(json.dumps(fixture()).encode(), "items", self.output)
        check.assert_called_once()
        self.assertEqual(len(self.data()["edges"]), 3)
        self.assertEqual(len(self.svg().findall('.//*[@class="cluster"]')), 2)

    def test_full_with_only_ownership_still_has_a_download(self):
        graph = fixture()
        graph["edges"] = [graph["edges"][-1]]
        with patch("bot.download", return_value="Download"):
            message = self.message(graph, "full")
        self.assertIn("no dependency edges", message)
        self.assertIn("Download", message)
        self.assertEqual(self.data(), graph)
        self.assertEqual(len(self.svg().findall('.//*[@class="edge"]')), 1)
