"""Exercise the production container against a temporary workspace."""

import json
import os
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import generate
import render


class WorkspaceTest(unittest.TestCase):
    def setUp(self):
        self.source = Path(self.enterContext(TemporaryDirectory())) / "source"
        self.source.mkdir()
        (self.source / "Cargo.toml").write_text(
            '[workspace]\nresolver = "2"\nmembers = ["client", "api", "tool"]\n'
        )
        for name in ("client", "api", "tool"):
            package = self.source / name
            (package / "src").mkdir(parents=True)
            manifest = f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
            if name == "client":
                manifest += """
[features]
default = ["enabled"]
enabled = []
extra = []
[dependencies]
api = { path = "../api" }
"""
            if name == "tool":
                # A workspace-wide analysis would activate the extra feature.
                manifest += '[dependencies]\nclient = { path = "../client", features = ["extra"] }\n'
            (package / "Cargo.toml").write_text(manifest)
        (self.source / "api/src/lib.rs").write_text("pub mod types { pub struct Request; }")
        (self.source / "tool/src/main.rs").write_text("fn main() {}")
        (self.source / "client/build.rs").write_text("""
fn main() {
    for var in ["GH_TOKEN", "GITHUB_TOKEN", "ACTIONS_CACHE_URL", "ACTIONS_RUNTIME_TOKEN",
                "GITHUB_OUTPUT", "HOST_ONLY"] {
        assert!(std::env::var_os(var).is_none());
    }
    assert!(std::fs::write("/source/.write-test", b"test").is_err());
    assert!(!std::path::Path::new("/var/run/docker.sock").exists());
}
""")
        (self.source / "client/src/lib.rs").write_text("""
pub mod transport {
    #[cfg(all(target_os = "linux", feature = "enabled"))]
    pub struct Sender(pub api::types::Request);
    pub trait Submit { fn send(&self); }
    impl Submit for Sender { fn send(&self) {} }
    impl Sender { pub fn send(&self, _: api::types::Request) {} }
    #[cfg(feature = "extra")]
    pub struct Extra;
}
""")
        subprocess.run(["cargo", "generate-lockfile"], cwd=self.source, check=True)

    def analyze(self, name):
        return json.loads(generate.analyze(self.source, name))

    @patch.dict(os.environ, HOST_ONLY="host", GH_TOKEN="host", GITHUB_TOKEN="host",
                ACTIONS_RUNTIME_TOKEN="host", ACTIONS_CACHE_URL="host", GITHUB_OUTPUT="host")
    def test_dependency_in_all_views(self):
        graph = self.analyze("client")
        self.assertNotIn("error", graph)
        for view in ("modules", "items", "full"):
            with self.subTest(view=view):
                projected = render._project(graph, view)
                labels = {n["id"]: n["label"] for n in projected["nodes"]}
                self.assertNotIn("client::transport::Extra", labels.values())
                edges = {
                    (labels[e["source"]], labels[e["target"]], e["kind"])
                    for e in projected["edges"]
                }
                if view == "modules":
                    self.assertIn(("client::transport", "api::types", "uses"), edges)
                else:
                    self.assertIn(("client::transport::Sender", "api::types::Request", "uses"), edges)
                if view == "full":
                    self.assertIn(("client", "client::transport", "owns"), edges)
                    methods = [i for i, label in labels.items() if label.endswith("::Sender::send")]
                    self.assertEqual(len(methods), 2)
                    targets = [e["source"] for e in graph["edges"] if e["source"] in methods
                               and labels[e["target"]] == "api::types::Request"]
                    self.assertEqual(len(targets), 1)

    def test_invalid_requests(self):
        self.assertEqual(self.analyze("absent"), {"error": "package"})
        self.assertEqual(self.analyze("tool"), {"error": "library"})
        lock = self.source / "Cargo.lock"
        stale = lock.read_text().replace("0.1.0", "0.2.0")
        lock.write_text(stale)
        self.assertEqual(self.analyze("client"), {"error": "analysis"})
        self.assertEqual(lock.read_text(), stale)
        lock.unlink()
        self.assertEqual(self.analyze("client"), {"error": "lockfile"})


if __name__ == "__main__":
    unittest.main()
