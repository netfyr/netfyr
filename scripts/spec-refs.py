#!/usr/bin/env python3
"""Check the spec declarations of commits and pull requests, and derive the
trailers that name a spec.

  spec-refs.py check-msg [--verify] FILE
      one commit message, as the commit-msg hook passes it
  spec-refs.py check-description [--verify] FILE
      a pull request description
  spec-refs.py check-range [--verify] BASE..HEAD
      the commits of a pull request
  spec-refs.py check-pr [--verify] --description FILE BASE..HEAD
      a pull request's commits and description together, as CI checks them
  spec-refs.py trailers --repo OWNER/REPO [--complete | --implements REF] PATH
      the trailer block naming a spec, derived from the spec board

A passing check prints its classification on stdout: the canonical spec path,
No-Spec for maintenance, or nothing when every commit is exempt. Diagnostics go
to stderr. Without --verify the checks work offline and check format only.

Env: NETFYR_SPECS_RAW, NETFYR_GITHUB_API and NETFYR_BOARD_API override where spec
files, pull requests and board metadata are read from. GITHUB_TOKEN, when set,
authenticates the GitHub API calls.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.parse

SPECS_REPO = "netfyr/specs"
NO_SPEC = "No-Spec"

BOARD_API = os.environ.get("NETFYR_BOARD_API") or "https://specs.netfyr.io/api/specs"
GITHUB_API = (os.environ.get("NETFYR_GITHUB_API") or "https://api.github.com").rstrip("/")
SPECS_RAW = (
    os.environ.get("NETFYR_SPECS_RAW") or f"https://raw.githubusercontent.com/{SPECS_REPO}/HEAD"
).rstrip("/")
TIMEOUT = 20

# The board's completion grammar, applied to the whole original message. re.ASCII
# keeps \b, \w and \d to ASCII as in the ECMAScript original, and stops IGNORECASE
# from folding non-ASCII letters such as the Kelvin sign onto "k".
BOARD_RE = re.compile(r"\bimplements:? ((?:[\w.-]+/[\w.-]+)?#(\d+))", re.IGNORECASE | re.ASCII)
# A final-paragraph line that must be a valid completion trailer, recognized or not.
COMPLETION_LINE_RE = re.compile(r"implements(?:[\s:]|$)", re.IGNORECASE | re.ASCII)
COMPLETION_RE = re.compile(r"Implements: ([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)#([1-9][0-9]*)")
REFERENCE_RE = re.compile(r"([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)#([1-9][0-9]*)")
REPO_RE = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")

FEATURE_RE = re.compile(r"([a-z0-9][a-z0-9-]*/)?[0-9]{3}-[a-z0-9-]+")
TOP_LEVEL_RE = re.compile(r"[a-z0-9][a-z0-9-]*")
# Lowercase slugs that read as "no spec" but are not the maintenance declaration.
NOT_A_SPEC = {"none", "no-spec", "nospec", "n-a", "na", "null", "tbd", "todo"}

TRAILER_RE = re.compile(r"([A-Za-z0-9][A-Za-z0-9-]*)([ \t]*):(.*)")
# Matched case-sensitively, as `git log --grep '^Spec: ...'` would find it.
DECLARATION_RE = re.compile(r"(?:Spec|No-Spec):")

AUTOSQUASH_RE = re.compile(r"(?:fixup|squash|amend)! ")
REVERT_SUBJECT_RE = re.compile(r'(?:Revert|Reapply) "')
REVERT_BODY_RE = re.compile(r"This reverts commit [0-9a-f]{7,40}\b")

DECLARE = (
    "end the message with 'Spec: <path>' for work on a requirement or "
    "'No-Spec: <reason>' for maintenance that preserves behavior"
)
COMPLETION_FORM = f"'Implements: {SPECS_REPO}#N'"


class Lookup(Exception):
    """Metadata could not be read, or does not settle the question asked."""


class NotFound(Lookup):
    pass


class NotOnBoard(Lookup):
    pass


def is_number(value):
    return isinstance(value, int) and not isinstance(value, bool)


def is_top_level(path):
    return not FEATURE_RE.fullmatch(path)


def path_problem(value):
    """Why VALUE is not a canonical spec reference, or None if it is one."""
    if FEATURE_RE.fullmatch(value):
        return None
    if "://" in value or value.startswith("www."):
        return "is a URL; use the spec's path in netfyr/specs without .md, such as core/002-schema-validation"
    if value.endswith(".md"):
        return f"carries the .md extension; write '{value[:-3]}'"
    if re.fullmatch(r"#?[0-9]+", value):
        return "is a bare number; use the spec's path, such as core/002-schema-validation"
    if re.fullmatch(r"spec[- _]?[0-9]+", value, re.IGNORECASE):
        return "is a title number; use the spec's path, such as core/002-schema-validation"
    if value.lower() in NOT_A_SPEC:
        return "is not a spec; declare maintenance as 'No-Spec: <reason>'"
    if value != value.lower():
        return "is not lowercase; spec paths and slugs are lowercase"
    if TOP_LEVEL_RE.fullmatch(value):
        return None
    return "is neither a feature spec path (area/NNN-slug) nor a top-level slug"


class Line:
    __slots__ = ("number", "text")

    def __init__(self, number, text):
        self.number = number
        self.text = text


class Trailer:
    __slots__ = ("continued", "gap", "key", "line", "value")

    def __init__(self, key, gap, value, line):
        self.key = key
        self.gap = gap
        self.value = value
        self.line = line
        self.continued = False


def paragraphs(text, comment):
    """Split TEXT the way `git stripspace --strip-comments` would clean it,
    keeping each line's number in the original text."""
    paras, current = [], []
    for number, line in enumerate(text.split("\n"), 1):
        if comment and line.startswith(comment):
            continue
        line = line.rstrip(" \t\r\f\v")
        if line:
            current.append(Line(number, line))
        elif current:
            paras.append(current)
            current = []
    if current:
        paras.append(current)
    return paras


def parse_trailers(lines):
    """The trailers of a final paragraph, and the lines that are not trailers."""
    trailers, other, previous = [], [], None
    for line in lines:
        if line.text[:1] in (" ", "\t") and previous is not None:
            previous.continued = True
            continue
        match = TRAILER_RE.fullmatch(line.text)
        if match:
            previous = Trailer(match.group(1), match.group(2), match.group(3), line)
            trailers.append(previous)
        else:
            previous = None
            other.append(line)
    return trailers, other


def line_number(text, match):
    return text.count("\n", 0, match.start()) + 1


def completion_problem(line):
    match = BOARD_RE.match(line)
    if not match:
        return f"'{line}' is a malformed completion line; the trailer is exactly {COMPLETION_FORM}"
    if line[10:11] != ":":
        return f"'{line}' lacks the colon; a new completion trailer is written {COMPLETION_FORM}"
    if line[:10] != "Implements":
        return f"write '{line}' with the key 'Implements:'"
    if match.group(1).startswith("#"):
        number = match.group(2)
        return (
            f"'{line}' does not say which repository #{number} is in, so the spec board would read it "
            f"as #{number} of this repository rather than of {SPECS_REPO}; "
            f"write 'Implements: {SPECS_REPO}#{number}'"
        )
    if match.end() != len(line):
        return f"'{line}' has text after the reference; the trailer is exactly {COMPLETION_FORM}"
    return f"'{line}' is not {COMPLETION_FORM}"


class Checked:
    """The outcome of checking one commit message or pull request description."""

    def __init__(self, label, name=None):
        self.label = label
        self.name = name or label
        self.errors = []
        self.path = None
        self.top_level = False
        self.maintenance = False
        self.completion = None
        # Merge, revert or autosquash commit, which may omit its declaration.
        self.exempt = False

    def fail(self, text):
        self.errors.append(text)

    @property
    def ok(self):
        return not self.errors

    @property
    def classification(self):
        if self.path:
            return self.path
        return NO_SPEC if self.maintenance else ""

    @property
    def advances(self):
        """Whether this commit counts as referencing a spec work when ordering the closer commit."""
        return self.path is not None and (not self.exempt or self.completion is not None)


def is_revert(paras):
    if REVERT_SUBJECT_RE.match(paras[0][0].text):
        return True
    return any(REVERT_BODY_RE.match(line.text) for para in paras[1:] for line in para)


def check_message(text, label, name=None, description=False, parents=1, merging=False, comment="#"):
    res = Checked(label, name)
    text = text.replace("\r\n", "\n")
    # The board reads the original text, comments and all, so this comes first.
    found = list(BOARD_RE.finditer(text))
    paras = paragraphs(text, comment)
    if not paras:
        res.fail(f"the message is empty; {DECLARE}")
        return res

    # A commit's first paragraph is its subject, which never holds trailers.
    if description or len(paras) > 1:
        final, earlier = paras[-1], paras[:-1]
    else:
        final, earlier = [], paras

    for para in earlier:
        for line in para:
            if DECLARATION_RE.match(line.text):
                res.fail(
                    f"'{line.text}' sits above the final paragraph, the only one read as "
                    "trailers; move it there or reword it"
                )

    trailers, other = parse_trailers(final)
    completions = [line for line in final if COMPLETION_LINE_RE.match(line.text)]
    other = [line for line in other if not COMPLETION_LINE_RE.match(line.text)]
    specs = [t for t in trailers if t.key.lower() == "spec"]
    nospecs = [t for t in trailers if t.key.lower() == "no-spec"]

    if (specs or nospecs or completions) and other:
        res.fail(
            f"the final paragraph mixes trailers with other text ('{other[0].text}'); "
            "separate the trailers from it with a blank line"
        )

    for trailer in specs + nospecs:
        canonical = "Spec" if trailer.key.lower() == "spec" else "No-Spec"
        if trailer.key != canonical or trailer.gap:
            res.fail(f"write '{trailer.key}{trailer.gap}:' as '{canonical}:'")
    unit = "a pull request names" if description else "a commit implements"
    if len(specs) > 1:
        res.fail(f"{len(specs)} Spec: declarations; {unit} exactly one spec")
    if len(nospecs) > 1:
        res.fail(f"{len(nospecs)} No-Spec: declarations; give one reason")
    if specs and nospecs:
        res.fail("both Spec: and No-Spec:; declare either the spec this implements or why it is maintenance")

    path = None
    if len(specs) == 1 and not nospecs:
        trailer = specs[0]
        value = trailer.value.strip()
        if not value:
            res.fail("'Spec:' names no spec")
        elif trailer.value != " " + value:
            res.fail(f"write 'Spec: {value}' with a single space after the colon")
        elif trailer.continued:
            res.fail(f"'Spec: {value}' continues onto an indented line; the path stands alone")
        else:
            problem = path_problem(value)
            if problem:
                res.fail(f"'Spec: {value}' {problem}")
            else:
                path = value

    reasoned = False
    if len(nospecs) == 1 and not specs:
        trailer = nospecs[0]
        if not trailer.value.strip():
            extra = "; an indented continuation does not supply it" if trailer.continued else ""
            res.fail(f"'No-Spec:' gives no reason on its line{extra}")
        elif not trailer.value.startswith(" "):
            res.fail(f"write 'No-Spec: {trailer.value.strip()}' with a space after the colon")
        else:
            reasoned = True

    completion = None
    if len(found) > 1:
        listed = ", ".join(f"line {line_number(text, m)}: '{m.group(0)}'" for m in found)
        res.fail(
            f"{len(found)} completion references ({listed}); the board acts on each, so the "
            f"only one allowed is the single {COMPLETION_FORM} trailer"
        )
    if found and nospecs:
        res.fail("a No-Spec: message cannot contain a completion reference; the board would mark a spec implemented")
    if len(completions) > 1:
        res.fail(f"{len(completions)} completion lines in the final paragraph; a completing commit carries one")
    elif completions:
        line = completions[0]
        match = COMPLETION_RE.fullmatch(line.text)
        if not match:
            res.fail(completion_problem(line.text))
        elif match.group(1) != SPECS_REPO:
            res.fail(
                f"'{line.text}' names {match.group(1)}, but specs are published in {SPECS_REPO}; "
                f"write 'Implements: {SPECS_REPO}#{match.group(2)}'"
            )
        elif any(t.line is line and t.continued for t in trailers):
            res.fail(f"'{line.text}' continues onto an indented line; the trailer stands alone")
        else:
            completion = int(match.group(2))
    if len(found) == 1:
        on_trailer = {line.number for line in completions}
        match = found[0]
        if line_number(text, match) not in on_trailer:
            res.fail(
                f"'{match.group(0)}' on line {line_number(text, match)} is a completion reference "
                "outside the final-paragraph trailer; the board would act on it, so remove or reword it"
            )

    if completion is not None:
        if path is None:
            res.fail("a completion trailer needs exactly one valid 'Spec: <path>' naming the spec it completes")
        elif is_top_level(path):
            res.fail(f"top-level specs end at approved, so 'Spec: {path}' cannot carry a completion trailer")

    if not description:
        res.exempt = (
            parents > 1 or merging or bool(AUTOSQUASH_RE.match(paras[0][0].text)) or is_revert(paras)
        )
    if not specs and not nospecs and completion is None:
        if not res.exempt:
            res.fail(f"no declaration in the final paragraph; {DECLARE}")
        elif found or completions:
            res.fail(
                "merge, revert and autosquash commits that contain a completion reference "
                f"need a declaration too; {DECLARE}"
            )

    if res.ok:
        if path is not None:
            res.path = path
            res.top_level = is_top_level(path)
            res.completion = completion
        elif reasoned:
            res.maintenance = True
    return res


def http_get(url, github=False):
    # Imported here: it doubles the start-up time of the offline commit-msg check.
    import urllib.error
    import urllib.request

    headers = {"User-Agent": "netfyr-spec-refs"}
    if github:
        headers["Accept"] = "application/vnd.github+json"
        headers["X-GitHub-Api-Version"] = "2022-11-28"
        token = os.environ.get("GITHUB_TOKEN")
        if token:
            headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=TIMEOUT) as response:
            return response.read(), response.headers
    except urllib.error.HTTPError as e:
        if e.code == 404:
            raise NotFound(f"{url} returned 404") from None
        raise Lookup(f"{url} returned HTTP {e.code}") from None
    except urllib.error.URLError as e:
        if isinstance(e.reason, FileNotFoundError):
            raise NotFound(f"{url} does not exist") from None
        raise Lookup(f"cannot read {url}: {e.reason}") from None
    except (OSError, ValueError) as e:
        raise Lookup(f"cannot read {url}: {e}") from None


def get_json(url, github=False):
    body, headers = http_get(url, github)
    try:
        return json.loads(body.decode("utf-8")), headers
    except ValueError:
        raise Lookup(f"{url} did not return JSON") from None


def next_link(headers, url):
    for part in (headers.get("Link") or "").split(","):
        match = re.match(r'\s*<([^>]*)>\s*;(.*)', part)
        if match and re.search(r'\brel="?next"?', match.group(2)):
            return urllib.parse.urljoin(url, match.group(1))
    return None


def fetch_board():
    url, seen, specs = BOARD_API, set(), []
    while url:
        if url in seen or len(seen) >= 100:
            raise Lookup("the board's pagination does not end")
        seen.add(url)
        page, _ = get_json(url)
        if not isinstance(page, dict) or not isinstance(page.get("specs"), list):
            raise Lookup(f"the board at {url} returned no spec list")
        if page.get("stale") is True:
            raise Lookup("the board reports that its metadata is stale; retry once it has refreshed")
        if page.get("stale") is not False:
            raise Lookup("the board does not say whether its metadata is current")
        specs.extend(page["specs"])
        following = page.get("next")
        if following is not None and not isinstance(following, str):
            raise Lookup(f"the board at {url} returned an unreadable next page")
        url = urllib.parse.urljoin(url, following) if following else None
    return specs


def board_entry(specs, repo, path):
    want = path + ".md"
    matches = [
        s for s in specs if isinstance(s, dict) and s.get("namespace") == repo and s.get("specPath") == want
    ]
    if not matches:
        raise NotOnBoard(f"the board lists no {repo} spec at {want}")
    if len(matches) > 1:
        ids = ", ".join(str(s.get("id")) for s in matches)
        raise Lookup(f"the board maps {repo} {want} to {len(matches)} specs ({ids}), so the mapping is ambiguous")
    return matches[0]


class Resolver:
    """Resolves references against netfyr/specs, the board and GitHub, once each."""

    def __init__(self):
        self._files = {}
        self._board = None
        self._completions = {}

    def board(self):
        if self._board is None:
            self._board = fetch_board()
        return self._board

    def spec_file(self, path):
        if path not in self._files:
            try:
                http_get(f"{SPECS_RAW}/{path}.md")
                self._files[path] = True
            except NotFound:
                self._files[path] = False
        return self._files[path]

    def completion_problems(self, path, number):
        key = (path, number)
        if key not in self._completions:
            self._completions[key] = self._completion_problems(path, number)
        return self._completions[key]

    def _completion_problems(self, path, number):
        problems = []
        entry = board_entry(self.board(), SPECS_REPO, path)
        if entry.get("kind") != "feature":
            problems.append(f"the board classifies {path} as {entry.get('kind')!r}; only feature specs complete")
        original = entry.get("pr")
        if not is_number(original):
            raise Lookup(f"the board records no publication PR for {path}")
        if original != number:
            problems.append(
                f"the board maps {path} to its original publication {SPECS_REPO}#{original}, not #{number}"
            )
        if entry.get("prState") != "merged":
            problems.append(f"the board records the publication of {path} as {entry.get('prState')!r}, not merged")
        return problems + self._publication_problems(path, number)

    def _publication_problems(self, path, number):
        """Whether NUMBER merged and added PATH, asked of GitHub independently of the board."""
        ref = f"{SPECS_REPO}#{number}"
        want = path + ".md"
        try:
            pr, _ = get_json(f"{GITHUB_API}/repos/{SPECS_REPO}/pulls/{number}", github=True)
        except NotFound:
            return [f"{ref} does not exist"]
        if not isinstance(pr, dict) or pr.get("number") != number:
            raise Lookup(f"GitHub did not describe {ref}")
        if pr.get("merged") is not True or not pr.get("merged_at"):
            return [f"{ref} was not merged, so it did not publish {want}"]
        base = pr.get("base") if isinstance(pr.get("base"), dict) else {}
        repo = base.get("repo") if isinstance(base.get("repo"), dict) else {}
        full, default, branch = repo.get("full_name"), repo.get("default_branch"), base.get("ref")
        if not all(isinstance(v, str) for v in (full, default, branch)):
            raise Lookup(f"GitHub's response does not say where {ref} merged")
        problems = []
        if full.lower() != SPECS_REPO.lower() or branch != default:
            problems.append(f"{ref} merged into {full} {branch}, not {SPECS_REPO} {default}")
        expected = pr.get("changed_files")
        if not is_number(expected):
            raise Lookup(f"GitHub does not say how many files {ref} changed")
        files = self._pr_files(number)
        if len(files) != expected:
            raise Lookup(f"GitHub listed {len(files)} of the {expected} files {ref} changed")
        statuses = [f.get("status") for f in files if f.get("filename") == want]
        if "added" not in statuses:
            if statuses:
                problems.append(
                    f"{ref} {statuses[0]} {want} rather than adding it; name the PR that originally published it"
                )
            else:
                problems.append(f"{ref} did not add {want}")
        return problems

    def _pr_files(self, number):
        url = f"{GITHUB_API}/repos/{SPECS_REPO}/pulls/{number}/files"
        files, seen = [], set()
        while url:
            if url in seen or len(seen) >= 100:
                raise Lookup(f"GitHub's file listing for {SPECS_REPO}#{number} does not end")
            seen.add(url)
            page, headers = get_json(url, github=True)
            if not isinstance(page, list) or not all(
                isinstance(f, dict) and isinstance(f.get("filename"), str) for f in page
            ):
                raise Lookup(f"GitHub returned an unreadable file listing for {SPECS_REPO}#{number}")
            files.extend(page)
            url = next_link(headers, url)
        return files


def verify(res, resolver):
    """Resolve an accepted real reference, and its completion trailer if any."""
    if not res.ok or res.path is None:
        return
    path = res.path
    try:
        if not resolver.spec_file(path):
            res.fail(f"{path}.md does not exist in the specs repository {SPECS_REPO}")
            return
        if res.top_level:
            try:
                entry = board_entry(resolver.board(), SPECS_REPO, path)
            except NotOnBoard:
                entry = {}
            if entry.get("kind") != "top-level" or entry.get("prState") != "merged":
                res.fail(f"'{path}' is not a published top-level spec, and a feature spec is cited by its path")
        if res.completion is not None:
            for problem in resolver.completion_problems(path, res.completion):
                res.fail(problem)
    except Lookup as e:
        res.fail(f"cannot verify 'Spec: {path}': {e}")


class RangeResult:
    def __init__(self):
        self.errors = []
        self.classification = ""
        self.closer = None

    @property
    def ok(self):
        return not self.errors


def range_commits(rev_range):
    if not rev_range or rev_range.startswith("-"):
        return None, "not a revision range"
    try:
        proc = subprocess.run(
            ["git", "log", "--reverse", "--topo-order", "-z", "--format=%H%n%P%n%B", rev_range, "--"],
            capture_output=True,
            check=False,
        )
    except OSError as e:
        return None, f"cannot run git: {e.strerror}"
    if proc.returncode != 0:
        return None, proc.stderr.decode("utf-8", "replace").strip()
    commits = []
    for record in proc.stdout.decode("utf-8", "replace").split("\0"):
        if not record:
            continue
        sha, parents, body = (record.split("\n", 2) + ["", ""])[:3]
        commits.append((sha, parents.split(), body))
    return commits, None


def check_range(rev_range, resolver):
    result = RangeResult()
    commits, error = range_commits(rev_range)
    if commits is None:
        result.errors.append(f"'{rev_range}' is not a revision range: {error}")
        return result
    if not commits:
        result.errors.append(f"no commits in {rev_range}; a check that examined nothing cannot pass")
        return result

    checked = []
    for sha, parents, body in commits:
        subject = body.split("\n", 1)[0]
        res = check_message(body, f'{sha[:12]} ("{subject}")', name=sha[:12], parents=len(parents))
        if resolver:
            verify(res, resolver)
        result.errors += [f"{res.label}: {e}" for e in res.errors]
        checked.append(res)

    # Range rules only see messages that passed the checks on their own.
    accepted = [res for res in checked if res.ok]
    by_path = {}
    for res in accepted:
        if res.path:
            by_path.setdefault(res.path, []).append(res.name)
    if len(by_path) > 1:
        listed = "; ".join(f"{path} in {', '.join(names)}" for path, names in by_path.items())
        result.errors.append(f"the commits must reference the same spec; instead they reference {len(by_path)} specs ({listed})")

    closers = [res for res in accepted if res.completion is not None]
    if len(closers) > 1:
        listed = ", ".join(res.label for res in closers)
        result.errors.append(f"at most one commit can carry an Implements: trailer; found ({listed})")
    elif closers:
        closer = closers[0]
        later = [res for res in accepted[accepted.index(closer) + 1:] if res.advances]
        if later:
            result.errors.append(
                f"{closer.label} completes the spec, but {later[-1].label} references a spec after it; "
                "move the Implements: trailer to the last commit with a spec"
            )
        result.closer = closer

    if result.ok:
        if by_path:
            result.classification = next(iter(by_path))
        elif any(res.maintenance for res in accepted):
            result.classification = NO_SPEC
    return result


def describe(classification):
    if classification == NO_SPEC:
        return "No-Spec"
    return f"'Spec: {classification}'" if classification else "nothing"


def check_pr(rev_range, text, resolver):
    commits = check_range(rev_range, resolver)
    desc = check_message(text, "pull request description", description=True)
    if resolver:
        verify(desc, resolver)
    errors = commits.errors + [f"{desc.label}: {e}" for e in desc.errors]
    if commits.ok and desc.ok:
        if commits.classification and desc.classification != commits.classification:
            errors.append(
                f"the description declares {describe(desc.classification)}, but the commits declare "
                f"{describe(commits.classification)}"
            )
        if desc.completion is not None:
            closer = commits.closer
            if closer is None:
                errors.append(
                    "the description carries a completion trailer that no commit carries; "
                    "the description alone cannot declare completion"
                )
            elif closer.completion != desc.completion:
                errors.append(
                    f"the description's 'Implements: {SPECS_REPO}#{desc.completion}' does not match "
                    f"'Implements: {SPECS_REPO}#{closer.completion}' on {closer.label}"
                )
    return errors, desc.classification


def read_text(path):
    try:
        with open(path, "rb") as f:
            return f.read().decode("utf-8", "replace")
    except OSError as e:
        sys.exit(f"FAIL: cannot read {path}: {e.strerror}")


def git_ok(*args):
    try:
        return subprocess.run(["git", *args], capture_output=True, check=False).returncode == 0
    except OSError:
        return False


def git_config(key):
    try:
        proc = subprocess.run(["git", "config", "--get", key], capture_output=True, text=True, check=False)
    except OSError:
        return None
    return proc.stdout.rstrip("\n") if proc.returncode == 0 else None


def hook_message(raw):
    """The part of a commit-msg file that becomes the message, and its comment string."""
    raw = raw.replace("\r\n", "\n")
    comment = git_config("core.commentString") or git_config("core.commentChar") or "#"
    prefix = r"\S+" if comment == "auto" else re.escape(comment)
    # Git drops everything below this line, including the diff of `commit -v`.
    scissors = re.search(r"^(" + prefix + r") -{24} >8 -{24}$", raw, re.MULTILINE)
    if scissors:
        raw = raw[: scissors.start()]
        comment = scissors.group(1)
    elif comment == "auto":
        comment = "#"
    return raw, comment


def merge_in_progress(text, comment):
    if git_ok("rev-parse", "-q", "--verify", "MERGE_HEAD"):
        return True
    # Amending a merge leaves no MERGE_HEAD behind; CI counts the parents instead.
    paras = paragraphs(text, comment)
    subject = paras[0][0].text if paras else ""
    return subject.startswith("Merge ") and git_ok("rev-parse", "-q", "--verify", "HEAD^2")


def finish(errors, classification):
    for error in errors:
        print(f"FAIL: {error}", file=sys.stderr)
    if errors:
        return 1
    if classification:
        print(classification)
    return 0


def cmd_check_msg(args):
    text, comment = hook_message(read_text(args.file))
    res = check_message(text, "commit message", merging=merge_in_progress(text, comment), comment=comment)
    if args.verify:
        verify(res, Resolver())
    return finish([f"{res.label}: {e}" for e in res.errors], res.classification)


def cmd_check_description(args):
    res = check_message(read_text(args.file), "pull request description", description=True)
    if args.verify:
        verify(res, Resolver())
    return finish([f"{res.label}: {e}" for e in res.errors], res.classification)


def cmd_check_range(args):
    result = check_range(args.range, Resolver() if args.verify else None)
    return finish(result.errors, result.classification)


def cmd_check_pr(args):
    errors, classification = check_pr(
        args.range, read_text(args.description), Resolver() if args.verify else None
    )
    return finish(errors, classification)


def cmd_trailers(args):
    repo, path = args.repo, args.path
    if not REPO_RE.fullmatch(repo):
        return finish([f"--repo takes OWNER/REPO, not '{repo}'"], "")
    problem = path_problem(path)
    if problem:
        return finish([f"'{path}' {problem}"], "")
    if args.implements is not None and not REFERENCE_RE.fullmatch(args.implements):
        return finish([f"--implements takes OWNER/REPO#N, not '{args.implements}'"], "")
    try:
        entry = board_entry(fetch_board(), repo, path)
    except Lookup as e:
        return finish([str(e)], "")

    kind = entry.get("kind")
    if kind not in ("feature", "top-level"):
        return finish([f"the board records {path} as {kind!r}, not as a feature or top-level spec"], "")
    if (kind == "top-level") != is_top_level(path):
        return finish([f"the board classifies {path} as {kind}, which its path contradicts"], "")

    lines = [f"Spec: {path}"]
    number, state = entry.get("pr"), entry.get("prState")
    if args.complete or args.implements is not None:
        if kind == "top-level":
            return finish([f"{path} is a top-level spec; top-level specs end at approved and are never completed"], "")
        if not is_number(number) or number <= 0:
            return finish([f"the board records no publication PR for {path}"], "")
        reference = f"{repo}#{number}"
        if state != "merged":
            return finish([f"{reference} has not merged ({state!r}), so {path} cannot be completed"], "")
        if args.implements is not None and args.implements != reference:
            return finish(
                [f"'{args.implements}' is not the original publication of {path}; the board maps it to {reference}"],
                "",
            )
        lines.append(f"Implements: {reference}")
    elif state != "merged":
        print(f"warning: {path} has no merged publication; CI resolves Spec: against published specs", file=sys.stderr)
    if entry.get("superseded") is True:
        print(f"warning: the board marks {path} as superseded", file=sys.stderr)
    return finish([], "\n".join(lines))


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Check spec references in commits and pull requests, and derive spec trailers."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("check-msg", help="check one commit message file")
    p.add_argument("--verify", action="store_true", help="resolve references online")
    p.add_argument("file")
    p.set_defaults(run=cmd_check_msg)

    p = sub.add_parser("check-description", help="check a pull request description")
    p.add_argument("--verify", action="store_true", help="resolve references online")
    p.add_argument("file")
    p.set_defaults(run=cmd_check_description)

    p = sub.add_parser("check-range", help="check the commits of a revision range")
    p.add_argument("--verify", action="store_true", help="resolve references online")
    p.add_argument("range", help="BASE..HEAD")
    p.set_defaults(run=cmd_check_range)

    p = sub.add_parser("check-pr", help="check a pull request's commits and description")
    p.add_argument("--verify", action="store_true", help="resolve references online")
    p.add_argument("--description", required=True, metavar="FILE")
    p.add_argument("range", help="BASE..HEAD")
    p.set_defaults(run=cmd_check_pr)

    p = sub.add_parser("trailers", help="print the trailers naming a spec")
    p.add_argument("--repo", required=True, help="the spec repository, such as netfyr/specs")
    group = p.add_mutually_exclusive_group()
    group.add_argument("--complete", action="store_true", help="add the completion trailer")
    group.add_argument("--implements", metavar="REF", help="add this completion reference after checking it")
    p.add_argument("path", help="the canonical spec path, such as core/004-network-backend")
    p.set_defaults(run=cmd_trailers)

    args = parser.parse_args(argv)
    return args.run(args)


if __name__ == "__main__":
    sys.exit(main())
