"""Exercise the GitHub event, authorization and reply boundaries offline."""

import json
import os
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.error import HTTPError

import bot
import generate
import render

SHA = "a" * 40
SVG_URL = "https://github.com/example/project/actions/runs/57/artifacts/381"
JSON_URL = "https://github.com/example/project/actions/runs/57/artifacts/382"
HTML_URL = "https://github.com/example/project/actions/runs/57/artifacts/383"


class Commands(unittest.TestCase):
    def setUp(self):
        self.event = {
            "action": "created",
            "issue": {"number": 18, "pull_request": {"url": "unused"}, "state": "open"},
            "comment": {
                "id": 123, "created_at": "2026-12-17T11:25:19Z", "body": "/dependency-graph client",
                "user": {"id": 8, "login": "author", "type": "User"},
            },
        }
        self.pr = {
            "user": {"id": 8}, "state": "open",
            "head": {"sha": SHA, "repo": {"fork": True}},
        }
        self.result = dict(result="success", outputs={"message": '"This view has no dependency edges."'})
        self.comments = []
        self.permission = "write"
        self.github = self.enterContext(patch("bot.api", side_effect=self.api))
        self.writer_id = 8

    def api(self, path, body=None):
        if path == "pulls/18":
            return self.pr
        if path == f"collaborators/{self.event['comment']['user']['login']}/permission":
            if self.permission is None:
                raise HTTPError(path, 404, "Not Found", {}, None)
            return {"permission": self.permission, "user": {"id": self.writer_id}}
        if path == "issues/18/comments":
            self.comments.append({
                "user": {"login": "github-actions[bot]"}, "body": body,
                "created_at": self.event["comment"]["created_at"],
            })
            return
        prefix = "issues/18/comments?since="
        if path.startswith(prefix):
            since, page = path.removeprefix(prefix).split("&per_page=100&page=")
            comments = [c for c in self.comments if c.get("updated_at", c["created_at"]) > since]
            first = (int(page) - 1) * 100
            return comments[first:first + 100]
        if path in ("actions/artifacts/381", "actions/artifacts/382", "actions/artifacts/383"):
            minute = {"381": "06", "382": "05", "383": "04"}[path.rsplit("/", 1)[1]]
            return dict(expired=False, expires_at=f"2027-01-02T14:{minute}:01Z", workflow_run={"id": 57})
        self.fail(f"Unexpected API call {path}")

    def test_new_pr_comment_only(self):
        for action in ("opened", "synchronize", "edited", "deleted"):
            self.assertFalse(bot.accept({**self.event, "action": action}))
        self.assertFalse(bot.accept({**self.event, "issue": {"number": 18}}))
        for text in ("", "Hi /dependency-graph client", "/dependency-graph client\nThanks!",
                     "`/dependency-graph client`", "/dependency-graphs client"):
            self.event["comment"]["body"] = text
            self.assertFalse(bot.accept(self.event))
        self.event["comment"]["user"]["type"] = "Bot"
        self.event["comment"]["body"] = "/dependency-graph client"
        self.assertFalse(bot.accept(self.event))
        self.github.assert_not_called()

    def test_only_author_or_write_access_even_for_usage(self):
        self.pr["user"]["id"] = 9
        self.permission = "read"
        self.assertFalse(bot.accept(self.event))
        self.event["comment"]["body"] = "/dependency-graph"
        self.assertFalse(bot.accept(self.event))
        for role in ("write", "maintain", "admin"):
            self.permission = role
            self.assertEqual(bot.accept(self.event), {"kind": "usage"})
        self.writer_id = 42
        self.assertFalse(bot.accept(self.event))
        self.writer_id = 8
        self.pr["state"] = "closed"
        self.assertFalse(bot.accept(self.event))

    def test_authorship_cannot_start_a_build(self):
        for fork in (True, False):
            self.pr["head"]["repo"]["fork"] = fork
            for permission in ("read", "triage", "none", None):
                self.permission = permission
                self.assertEqual(bot.accept(self.event)["kind"], "approval")
        self.permission = "admin"
        self.writer_id = 42
        self.assertNotEqual(bot.accept(self.event).get("kind"), "graph")

    def test_fork_author_can_ask_a_writer_to_run_the_graph(self):
        self.permission = "read"
        self.event["comment"]["body"] = "/dependency-graph client full"
        request = bot.accept(self.event)
        self.assertNotIn("sha", request)
        bot.reply(self.event, request, {"result": "skipped"})
        self.assertIn("write access", self.comments[0]["body"])
        self.assertIn("/dependency-graph client full", self.comments[0]["body"])
        self.event["comment"]["id"] += 1
        self.assertFalse(bot.accept(self.event))

        self.event["comment"]["user"].update(id=9, login="maintainer")
        self.writer_id = 9
        self.pr["head"]["sha"] = "b" * 40
        for permission in ("write", "maintain", "admin"):
            self.permission = permission
            self.assertEqual(bot.accept(self.event), dict(
                kind="graph", package="client", view="full", sha="b" * 40,
            ))

    def test_commands_during_a_build_and_cooldown_do_not_start_another(self):
        request = bot.accept(self.event)
        bot.reply(self.event, request, {"result": "failure"})
        self.comments[0]["created_at"] = "2026-12-17T11:30:00Z"
        self.event["comment"].update(id=124, body="/dependency-graph other items",
                                     created_at="2026-12-17T11:26:00Z")
        self.event["comment"]["user"].update(id=9, login="maintainer")
        self.writer_id = 9
        self.pr["head"]["sha"] = "b" * 40
        limited = bot.accept(self.event)
        self.assertEqual(limited["kind"], "limited")
        self.assertNotIn("sha", limited)
        bot.reply(self.event, limited, {"result": "skipped"})
        self.comments[-1]["created_at"] = "2026-12-17T11:30:05Z"
        self.assertIn("10 minutes", self.comments[-1]["body"])
        self.assertFalse(bot.accept(self.event))
        self.event["comment"].update(id=125, created_at="2026-12-17T11:39:59Z")
        self.assertEqual(bot.accept(self.event)["kind"], "limited")
        self.comments[0]["updated_at"] = "2026-12-17T11:38:00Z"
        self.event["comment"].update(id=126, created_at="2026-12-17T11:40:00Z")
        self.assertEqual(bot.accept(self.event)["kind"], "graph")

    def test_invalid_arguments(self):
        for args in ("", "client all", "client full extra", "--help", "$(id)", "x;echo", "a/b"):
            self.event["comment"]["body"] = "/dependency-graph " + args
            self.assertEqual(bot.accept(self.event), {"kind": "usage"})
        bot.reply(self.event, bot.accept(self.event), {})
        self.assertIn(bot.USAGE, self.comments[0]["body"])
        self.assertNotIn("a/b", self.comments[0]["body"])

    def test_fork_head_is_pinned_and_duplicate_delivery_has_one_reply(self):
        fake = {"user": {"login": "author"}, "body": "<!-- dependency-graph:123:graph -->",
                "created_at": self.event["comment"]["created_at"]}
        self.comments = [fake] * 100
        request = bot.accept(self.event)
        self.assertEqual(request, dict(
            kind="graph", package="client", view="modules", sha=SHA,
        ))
        self.pr["head"]["sha"] = "b" * 40
        bot.reply(self.event, request, self.result)
        bot.reply(self.event, request, self.result)
        self.assertFalse(bot.accept(self.event))
        self.assertEqual(len(self.comments), 101)
        body = self.comments[-1]["body"]
        for value in ("client", "modules", SHA[:12], "no dependency edges"):
            self.assertIn(value, body)

        self.event["comment"]["id"] += 1
        second = bot.accept(self.event)
        self.assertEqual(second["kind"], "limited")
        bot.reply(self.event, second, {"result": "skipped"})
        self.assertEqual(len(self.comments), 102)

    def test_long_workspace_package(self):
        package = "x" * 65
        self.event["comment"]["body"] = "/dependency-graph " + package
        self.assertEqual(bot.accept(self.event)["package"], package)

    def test_closed_while_running(self):
        request = bot.accept(self.event)
        self.pr["state"] = "closed"
        bot.reply(self.event, request, self.result)
        self.assertFalse(self.comments)

    @patch.dict(os.environ, GITHUB_REPOSITORY="example/project", GITHUB_RUN_ID="57")
    def test_fork_reply_links_only_to_the_viewer_and_uses_the_earliest_expiry(self):
        self.event["comment"]["body"] = "/dependency-graph client full"
        request = bot.accept(self.event)
        self.result["outputs"].update({
            "download": "true", "svg-url": SVG_URL, "json-url": JSON_URL,
            "html-url": HTML_URL, "message": '""',
        })
        bot.reply(self.event, request, self.result)
        body = self.comments[0]["body"]
        for value in ("client", "full", f"[View diagram]({HTML_URL})", "2027-01-02 at 14:04 UTC"):
            self.assertIn(value, body)
        self.assertNotIn(SVG_URL, body)
        self.assertNotIn(JSON_URL, body)
        for url in ("https://example.org", SVG_URL + ") @team", SVG_URL.replace("/57/", "/22/"), JSON_URL):
            self.assertEqual(bot.downloads(url, JSON_URL, HTML_URL), "The graph download is unavailable.")

        for unavailable in ("", HTML_URL.replace("/57/", "/22/"), SVG_URL):
            fallback = bot.downloads(SVG_URL, JSON_URL, unavailable)
            self.assertIn("[Open graph artifacts](https://github.com/example/project/actions/runs/57)", fallback)
            self.assertNotIn(SVG_URL, fallback)
            self.assertNotIn(JSON_URL, fallback)
            self.assertIn("2027-01-02 at 14:05 UTC", fallback)

    def test_failed_jobs_reply(self):
        request = bot.accept(self.event)
        for status, outputs, expected in (
            ("failure", {"checkout": "failure"}, "unavailable"),
            ("failure", None, "job limit"),
            ("cancelled", {}, "cancelled"),
        ):
            self.comments.clear()
            bot.reply(self.event, request, dict(result=status, outputs=outputs))
            self.assertIn(expected, self.comments[0]["body"])

    def test_unavailable_head(self):
        self.pr["head"] = None
        bot.reply(self.event, bot.accept(self.event), {"result": "skipped"})
        self.assertIn("unavailable", self.comments[0]["body"])

    @patch.dict(os.environ, GITHUB_REPOSITORY="example/project", GITHUB_RUN_ID="57")
    def test_artifact_lookup_failure_is_reported(self):
        artifact = dict(expired=False, expires_at="2027-01-02T14:05:01Z", workflow_run={"id": 57})
        for invalid in (artifact | {"workflow_run": None}, artifact | {"expires_at": None},
                        artifact | {"expired": True}, TimeoutError()):
            with self.subTest(invalid=invalid):
                self.github.side_effect = [artifact, invalid]
                self.assertEqual(bot.downloads(SVG_URL, JSON_URL, HTML_URL), "The graph download is unavailable.")


class Isolation(unittest.TestCase):
    @patch("generate.subprocess")
    def test_container_restrictions(self, tools):
        tools.Popen.return_value.__enter__.return_value.wait.return_value = 0
        generate.analyze(Path("source"), "client")
        args = tools.Popen.call_args.args[0]
        for flag in ("--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges"):
            self.assertIn(flag, args)
        self.assertEqual(args.count("--mount"), 1)
        self.assertIn(f"type=bind,src={Path('source').absolute()},dst=/source,readonly", args)
        self.assertFalse(any(arg.startswith(("--env", "-e")) for arg in args))

    @patch("generate.subprocess")
    def test_time_and_size_limits_remove_the_container(self, tools):
        tools.TimeoutExpired = subprocess.TimeoutExpired
        tools.check_output.side_effect = [
            subprocess.TimeoutExpired("head", 480), b"x" * (render.MAX_JSON + 1),
        ]
        process = tools.Popen.return_value.__enter__.return_value
        process.poll.return_value = None
        for reason in ("8 minute", "4 MiB"):
            with self.assertRaisesRegex(render.RenderError, reason):
                generate.analyze(Path("source"), "client")
            args = tools.Popen.call_args.args[0]
            name = args[args.index("--name") + 1]
            self.assertEqual(tools.run.call_args.args[0], ["docker", "rm", "-f", name])
        self.assertEqual(process.kill.call_count, 2)

    def test_errors_are_fixed_messages(self):
        for code, expected in (("package", "workspace package"), ("library", "no library"),
                               ("lockfile", "Cargo.lock"), ("@team", "invalid graph data")):
            with self.assertRaisesRegex(render.RenderError, expected):
                render.render(json.dumps({"error": code}).encode(), "items", Path("unused"))
