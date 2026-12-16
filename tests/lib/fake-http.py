#!/usr/bin/env python3
"""Serve a directory over HTTP in place of a remote service.

  fake-http.py ROOT PORT_FILE LOG_FILE

A request for /a/b serves ROOT/a/b or ROOT/a/b.json, and with ?page=K for K > 1,
ROOT/a/b@K. A sibling file with a .status suffix holds a status code to answer
with instead, and one with a .link suffix a Link header in which {base} stands
for this server. The listening port is written to PORT_FILE once it is ready.
Each request is appended to LOG_FILE as its path and whether it carried an
Authorization header.
"""

import http.server
import os
import sys
import urllib.parse

root, port_file, log_file = sys.argv[1:4]


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        with open(log_file, "a") as log:
            log.write(f"{self.path} {'auth' if self.headers.get('Authorization') else '-'}\n")
        relative = urllib.parse.unquote(url.path).lstrip("/")
        if ".." in relative.split("/"):
            return self.reply(400, b"")
        page = urllib.parse.parse_qs(url.query).get("page", ["1"])[0]
        base = os.path.join(root, relative)
        candidates = [f"{base}@{page}"] if page != "1" else [base, base + ".json"]
        for path in candidates:
            if os.path.isfile(path + ".status"):
                with open(path + ".status") as f:
                    return self.reply(int(f.read().strip()), b"")
            if os.path.isfile(path):
                headers = {}
                if os.path.isfile(path + ".link"):
                    with open(path + ".link") as f:
                        link = f.read().strip()
                    headers["Link"] = link.replace("{base}", f"http://127.0.0.1:{self.server.server_port}")
                with open(path, "rb") as f:
                    return self.reply(200, f.read(), headers)
        self.reply(404, b"not found")

    def reply(self, code, body, headers=None):
        self.send_response(code)
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(port_file + ".tmp", "w") as f:
    f.write(str(server.server_port))
os.rename(port_file + ".tmp", port_file)
server.serve_forever()
