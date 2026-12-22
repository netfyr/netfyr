import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import render


def fixture():
    return {
        "nodes": [
            dict(id=1, module="app", label="app::run"),
            dict(id=2, module="app", label="app::start"),
            dict(id=3, module="lib::io", label="lib::io::send"),
            dict(id=4, module="app", label="app::unused"),
        ],
        "edges": [
            dict(source=1, target=2, kind="uses"),
            dict(source=1, target=3, kind="uses"),
            dict(source=1, target=3, kind="uses"),
            dict(source=2, target=3, kind="uses"),
            dict(source=1, target=4, kind="owns"),
        ],
    }


class RenderTests(unittest.TestCase):
    def setUp(self):
        self.output = Path(self.enterContext(tempfile.TemporaryDirectory()))

    @patch("render._renders", return_value=True)
    def test_projections(self, check):
        raw = json.dumps(fixture()).encode()
        modules = render.render(raw, "modules", self.output)
        self.assertIn('n0["app"]', modules)
        self.assertIn('n1["lib::io"]', modules)
        self.assertIn("n0 --> n1", modules)
        self.assertEqual(modules.count("-->"), 1)

        items = render.render(raw, "items", self.output)
        self.assertNotIn("unused", items)
        self.assertIn('subgraph m1 ["lib::io"]', items)
        self.assertIn('n3["send"]', items)
        self.assertEqual(items.count("-->"), 3)
        for edge in ("n1 --> n2", "n1 --> n3", "n2 --> n3"):
            self.assertIn(edge, items)
        self.assertEqual(check.call_count, 2)
        self.assertFalse(list(self.output.iterdir()))

    def test_empty_after_projection(self):
        graph = fixture()
        graph["edges"] = [graph["edges"][0], graph["edges"][-1]]
        modules = render.render(json.dumps(graph).encode(), "modules", self.output)
        self.assertIn("no dependency edges", modules)
        graph["edges"].pop(0)
        items = render.render(json.dumps(graph).encode(), "items", self.output)
        self.assertIn("no dependency edges", items)

    @patch("render.subprocess.run")
    def test_rejects_untrusted_data_before_rendering(self, run):
        graph = fixture()
        for field, value in (
            ("nodes", [graph["nodes"][0]] * 2),
            ("nodes", [None]),
            ("edges", [dict(source=True, target=2, kind="uses")]),
            ("edges", [dict(source=1, target=99, kind="uses")]),
            ("edges", [dict(source=1, target=2, kind="click")]),
            ("nodes", [dict(id=1, module="x", label="bad\nlabel"), *graph["nodes"][1:]]),
            ("nodes", [dict(id=1, module="x", label="x" * 513), *graph["nodes"][1:]]),
            ("url", "https://example.org"),
        ):
            with self.subTest(field=field, value=value), self.assertRaises(render.RenderError):
                render.render(json.dumps({**graph, field: value}).encode(), "full", self.output)
        for data in (
            b"[", b"[" * 5000, b"\xff", b'{"nodes":[],"nodes":[],"edges":[]}',
            b" " * (render.MAX_JSON + 1),
        ):
            with self.assertRaises(render.RenderError):
                render.render(data, "full", self.output)
        run.assert_not_called()

    @patch("render.subprocess.run", side_effect=subprocess.TimeoutExpired("neato", 50))
    def test_timeout(self, run):
        with self.assertRaisesRegex(render.RenderError, "60 second"):
            render.render(json.dumps(fixture()).encode(), "full", self.output)
        routed, straight = run.call_args_list
        self.assertIn("-Gsplines=polyline", routed.args[0])
        self.assertIn("-Gsplines=line", straight.args[0])
        self.assertEqual(routed.kwargs["input"], straight.kwargs["input"])
        self.assertEqual(routed.kwargs["timeout"] + straight.kwargs["timeout"], 60)
        self.assertFalse(list(self.output.iterdir()))
