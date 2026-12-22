"""Authorize a new PR comment and publish one reply from the trusted checkout."""

import json
import os
import re
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import quote
from urllib.request import Request, urlopen

USAGE = ("Post `/dependency-graph <package> [modules|items|full]` in a separate "
         "comment. The default view is `modules`.")
COOLDOWN_MINUTES = 10


def api(path, body=None):
    url = f"https://api.github.com/repos/{os.environ['GITHUB_REPOSITORY']}/{path}"
    request = Request(url, headers={
        "Accept": "application/vnd.github+json",
        "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
        "Content-Type": "application/json",
    }, data=json.dumps({"body": body}).encode() if body is not None else None)
    with urlopen(request, timeout=20) as response:
        return json.load(response)


def command(event):
    if (event.get("action") != "created" or not event["issue"].get("pull_request")
            or event["issue"]["state"] != "open" or event["comment"]["user"]["type"] != "User"):
        return None
    lines = event["comment"]["body"].strip().splitlines()
    if len(lines) != 1:
        return None
    parts = lines[0].split()
    if parts[0] != "/dependency-graph":
        return None
    if len(parts) == 2:
        parts.append("modules")
    if (len(parts) != 3 or not re.fullmatch(r"\w[\w-]*", parts[1])
            or parts[2] not in ("modules", "items", "full")):
        return {}
    return {"package": parts[1], "view": parts[2]}


def can_build(user):
    try:
        access = api(f"collaborators/{quote(user['login'], safe='')}/permission")
    except HTTPError as error:
        if error.code == 404:
            error.close()
            return False
        raise
    return ((access["user"] or {}).get("id") == user["id"]
            and access["permission"] in ("admin", "write", "maintain"))


def recent_replies(event):
    # Runs on one PR are serialized through publication. A command posted
    # during a build must still see that build's reply after waiting in line.
    created = datetime.fromisoformat(event["comment"]["created_at"])
    cutoff = created - timedelta(minutes=COOLDOWN_MINUTES)
    since = cutoff.strftime("%Y-%m-%dT%H:%M:%SZ")
    replies = {}
    page = 1
    while True:
        comments = api(f"issues/{event['issue']['number']}/comments?since={since}&per_page=100&page={page}")
        for comment in comments:
            if (comment["user"] or {}).get("login") != "github-actions[bot]":
                continue
            match = re.match(r"<!-- dependency-graph:(\d+):([a-z]+) -->", comment.get("body") or "")
            # GitHub's since filter uses update time. Edits don't extend the limit.
            if match and datetime.fromisoformat(comment["created_at"]) > cutoff:
                replies[int(match[1])] = match[2]
        if len(comments) < 100:
            return replies
        page += 1


def accept(event):
    args = command(event)
    if args is None:
        return {}
    pr = api(f"pulls/{event['issue']['number']}")
    if pr["state"] != "open":
        return {}
    user = event["comment"]["user"]
    writer = can_build(user)
    if not writer and user["id"] != (pr["user"] or {}).get("id"):
        return {}
    replies = recent_replies(event)
    if event["comment"]["id"] in replies:
        return {}
    if not args:
        return {"kind": "usage"}
    if not writer:
        return {} if "approval" in replies.values() else {"kind": "approval", **args}
    if "graph" in replies.values():
        return {"kind": "limited", **args}
    sha = (pr.get("head") or {}).get("sha")
    if not re.fullmatch("[0-9a-f]{40}", sha or ""):
        return {"kind": "unavailable", **args}
    return {"kind": "graph", "sha": sha, **args}


def run_url():
    repo = os.environ["GITHUB_REPOSITORY"]
    run = os.environ["GITHUB_RUN_ID"]
    return f"https://github.com/{repo}/actions/runs/{run}"


def artifact_id(url):
    # Only link to artifacts returned by upload-artifact for this run.
    match = re.fullmatch(re.escape(run_url()) + r"/artifacts/([1-9][0-9]*)", url)
    return match[1] if match else None


def artifact_expiry(url):
    if not (aid := artifact_id(url)):
        return None
    try:
        artifact = api(f"actions/artifacts/{aid}")
        run = int(os.environ["GITHUB_RUN_ID"])
        if artifact["expired"] or (artifact.get("workflow_run") or {}).get("id") != run:
            return None
        return datetime.fromisoformat(artifact["expires_at"]).astimezone(timezone.utc)
    except (OSError, ValueError, TypeError, KeyError):
        return None


def downloads(svg_url, json_url, html_url):
    svg_expiry = artifact_expiry(svg_url)
    json_expiry = artifact_expiry(json_url)
    if svg_expiry is None or json_expiry is None or svg_url == json_url:
        return "The graph download is unavailable."
    expires = min(svg_expiry, json_expiry)
    diagram = f"The viewer is unavailable. [Open graph artifacts]({run_url()})."
    if html_url and html_url not in (svg_url, json_url):
        if html_expiry := artifact_expiry(html_url):
            expires = min(expires, html_expiry)
            diagram = f"[View diagram]({html_url})"
    return (f"{diagram}\n\n"
            f"GitHub sign-in required. Available until {expires:%Y-%m-%d at %H:%M UTC}.")


def graph_message(request, generation):
    if request["kind"] == "approval":
        return ("The build can run code from this PR. Ask someone with write access "
                f"to review the current head and post `/dependency-graph {request['package']} "
                f"{request['view']}` in a new comment.")
    if request["kind"] == "limited":
        return (f"Wait {COOLDOWN_MINUTES} minutes after the last graph result on this PR, "
                "then post the command again.")
    outputs = generation.get("outputs") or {}
    if request["kind"] == "unavailable" or outputs.get("checkout") == "failure":
        return "The requested PR head is unavailable."
    if generation["result"] == "cancelled":
        return f"Graph generation was cancelled. Try again in {COOLDOWN_MINUTES} minutes."
    if generation["result"] != "success" or not outputs.get("message"):
        return "Graph generation failed or exceeded the job limit."
    message = json.loads(outputs["message"])
    if outputs.get("download") == "true":
        links = downloads(outputs.get("svg-url", ""), outputs.get("json-url", ""),
                          outputs.get("html-url", ""))
        return f"{message}\n\n{links}" if message else links
    return message


def reply(event, request, generation):
    if request["kind"] == "usage":
        body = USAGE
    else:
        title = f"Dependency graph for `{request['package']}` (`{request['view']}`)"
        if request.get("sha"):
            title += f" at `{request['sha'][:12]}`"
        body = f"{title}\n\n{graph_message(request, generation)}"

    number = event["issue"]["number"]
    comment_id = event["comment"]["id"]
    if comment_id not in recent_replies(event) and api(f"pulls/{number}")["state"] == "open":
        marker = f"<!-- dependency-graph:{comment_id}:{request['kind']} -->"
        api(f"issues/{number}/comments", f"{marker}\n{body}")


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    if sys.argv[1] == "accept":
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            for key, value in accept(event).items():
                print(f"{key}={value}", file=out)
    elif sys.argv[1] == "reply":
        reply(event, json.loads(os.environ["REQUEST"]), json.loads(os.environ["GENERATION"]))
