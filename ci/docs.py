#!/usr/bin/env python3
"""The documentation: its links checked, and made into a book for the site.

  docs.py check                         every link and anchor in the repository's Markdown files
  docs.py build <new folder> [--ref R]  the book (HTML), links to files outside it going to GitHub
                                        at R (a tag; default main). Needs mdbook ($MDBOOK) and
                                        takes mermaid.min.js from $MERMAID, if set.

The book has what docs/README.md lists, in its order: a section per heading, a
page per link in a table's first column. The plugins' READMEs come below
docs/plugins.md. A document that isn't listed fails the check. Pages outside
docs/ are fine: their links are rewritten. Web addresses aren't visited.
"""

import argparse
import json
import os
import posixpath
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parent.parent
REPO = "https://github.com/hyarthi/flwrs"
SITE = "https://hyarthi.github.io/flwrs/docs/"
INDEX = "docs/README.md"
OVERVIEW = "README.md"
LOGO = "flwrs-logo.svg"

FENCE = re.compile(r"^( *)(`{3,}|~{3,})[^\n]*\n.*?^ *\2`*[ \t]*$", re.M | re.S)
CODE = re.compile(r"(?<!`)(`+)(?!`)(.+?)(?<!`)\1(?!`)", re.S)
# [text](target), the text possibly holding an image; and HTML's href / src.
LINK = re.compile(r"(?<=\]\()(?P<md>[^()\s]+(?:\([^()\s]*\)[^()\s]*)*)(?=(?:\s+\"[^\"]*\")?\))")
HTML = re.compile(r"(?<=\s)(?:href|src)=\"(?P<html>[^\"]+)\"")
HEADING = re.compile(r"^(#{1,6})[ \t]+(.+?)[ \t]*#*$", re.M)


def read(path):
    return (ROOT / path).read_text(encoding="utf-8")


def blank(match):
    return re.sub(r"[^\n]", " ", match.group(0))


def prose(text):
    """The text with code blanked out, every other character where it was."""
    return CODE.sub(blank, FENCE.sub(blank, text))


def plain(heading):
    """A heading's text without its Markdown."""
    heading = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    return re.sub(r"<[^>]+>|[`*]", "", heading).strip()


def anchors(text):
    """The anchors GitHub gives a document's headings, and its own ones."""
    found, seen = set(), {}
    body = FENCE.sub(blank, text)
    for _, heading in HEADING.findall(body):
        slug = re.sub(r"[^\w\- ]", "", plain(heading).lower()).replace(" ", "-")
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        found.add(f"{slug}-{count}" if count else slug)
    found.update(re.findall(r"<[^>]+\s(?:id|name)=\"([^\"]+)\"", body))
    return found


def links(text):
    for pattern, group in ((LINK, "md"), (HTML, "html")):
        for match in pattern.finditer(prose(text)):
            yield match.start(group), match.end(group), match.group(group)


def documents():
    """The repository's Markdown files, new ones too; not ignored ones, notes and results."""
    files = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "*.md"],
        cwd=ROOT, capture_output=True, text=True, check=True,
    ).stdout.split("\0")
    skip = ("bench/results/", "app/schema/otlp/")
    return sorted(
        f for f in files
        if f and not f.endswith(".tmp.md") and not f.startswith(skip) and (ROOT / f).is_file()
    )


def resolve(source, target):
    """What a link in `source` names: (path in the repository, anchor), or None for the web."""
    path, _, anchor = target.partition("#")
    for prefix in (f"{REPO}/blob/main/", f"{REPO}/tree/main/"):
        if path.startswith(prefix):
            return unquote(path[len(prefix):]).rstrip("/"), anchor
    if path == REPO and anchor:
        return OVERVIEW, anchor
    if re.match(r"[a-z][a-z0-9+.-]*:", path) or path.startswith("//"):
        return None
    if not path:
        return source, anchor
    joined = posixpath.normpath(posixpath.join(posixpath.dirname(source), unquote(path)))
    return joined, anchor


def pages():
    """The book: [(section or None, [(document, page, level, name)])], and document → page."""
    text = read(INDEX)
    plugins = [p for p in documents() if re.fullmatch(r"plugins/[^/]+/README\.md", p)]
    plugins.sort(key=lambda p: plugin_name(p).lower())
    front = [(INDEX, "index.md", 0, "Documentation"),
             (OVERVIEW, "overview.md", 0, "Overview and quickstart")]
    book, page_of = [(None, front)], {}
    for part in re.split(r"^## +", text, flags=re.M)[1:]:
        section, _, body = part.partition("\n")
        entries = []
        for row in re.findall(r"^\| *(\[.*?) *\|", body, re.M):
            for name, target in re.findall(r"\[([^\]]+)\]\(([^)]+)\)", row):
                found = resolve(INDEX, target)
                if found and not found[1]:
                    name = name[0].upper() + name[1:] if " " in name else name
                    entries.append((found[0], page_name(found[0]), 0, name))
                    if found[0] == "docs/plugins.md":
                        entries += [(p, page_name(p), 1, plugin_name(p)) for p in plugins]
        book.append((section.strip(), entries))
    for _, entries in book:
        for document, page, _, _ in entries:
            if document in page_of or page in page_of.values():
                raise SystemExit(f"{INDEX}: {document} is listed twice, or its page {page} is taken")
            page_of[document] = page
    return book, page_of


def plugin_name(readme):
    return json.loads(read(posixpath.dirname(readme) + "/manifest.json"))["name"]


def page_name(document):
    if document.startswith("docs/"):
        return document[len("docs/"):]
    folder = posixpath.dirname(document)
    if folder:
        name = {
            "bench": "benchmarks", "release": "release-builds", "deploy": "deployment-examples",
            "plugin": "sdk", "examples/plugins": "example-plugins", "release/image": "container",
            "deploy/helm/flwrs": "helm-chart", "deploy/helm/flwrs-operator": "helm-operator",
        }.get(folder, folder)
        return name.replace("_", "-") + ".md"
    return posixpath.basename(document).lower()


def check():
    problems, known = [], {}

    def anchors_of(path):
        if path not in known:
            known[path] = anchors(read(path))
        return known[path]

    everything = documents()
    _, page_of = pages()
    documents_of = {page[:-3] + ".html": doc for doc, page in page_of.items()}
    documents_of[""] = INDEX
    count = 0
    for source in everything:
        text = read(source)
        for start, _, target in links(text):
            count += 1
            where = f"{source}:{text.count(chr(10), 0, start) + 1}: {target}"
            if target.startswith(SITE):
                page, _, anchor = target[len(SITE):].partition("#")
                if page not in documents_of:
                    problems.append(f"{where}: the book has no such page")
                    continue
                path = documents_of[page]
            else:
                found = resolve(source, target)
                if found is None:
                    continue
                path, anchor = found
            if path.startswith("..") or not (ROOT / path).exists():
                problems.append(f"{where}: no such file")
            elif ".tmp." in path:
                problems.append(f"{where}: a working note, not in the repository")
            elif anchor and path.endswith(".md") and anchor not in anchors_of(path):
                problems.append(f"{where}: no such heading")
    for target in re.findall(r'href="docs/([^"]*)"', read("site/index.html")):
        page, _, anchor = target.partition("#")
        if page not in documents_of or (anchor and anchor not in anchors_of(documents_of[page])):
            problems.append(f"site/index.html: docs/{target}: no such page or heading in the book")
    for document in everything:
        if document.startswith("docs/") and document not in page_of:
            problems.append(f"{document}: not listed in {INDEX}")
    for problem in problems:
        print(problem, file=sys.stderr)
    print(f"{count} links in {len(everything)} documents, {len(problems)} problems")
    return not problems


def rewrite(document, page_of, ref):
    """A document's text as a page of the book."""
    text, out, last = read(document), [], 0
    page = page_of[document]
    for start, end, target in sorted(links(text)):
        found = None if target.startswith("#") else resolve(document, target)
        if found is None:
            continue
        path, anchor = found
        anchor = f"#{anchor}" if anchor else ""
        if path in page_of:
            new = posixpath.relpath(page_of[path], posixpath.dirname(page) or ".") + anchor
        elif path == LOGO:
            new = posixpath.relpath(LOGO, posixpath.dirname(page) or ".")
        elif re.search(r"\.(svg|png|jpg|gif)$", path):
            new = f"https://raw.githubusercontent.com/hyarthi/flwrs/{ref}/{path}"
        else:
            kind = "tree" if (ROOT / path).is_dir() else "blob"
            new = f"{REPO}/{kind}/{ref}/{path}{anchor}"
        out += [text[last:start], new]
        last = end
    return "".join(out) + text[last:]


# On top of mdBook's own style: the logo beside the title, tables at the left
# like the text around them. A table without a header (docs/README.md's) gets
# the page's width, so that the columns of several line up.
STYLE = """\
.menu-title::before {
  content: "";
  display: inline-block;
  width: 1.1em;
  height: 1.1em;
  margin-inline-end: 0.35em;
  vertical-align: -0.15em;
  background: url("flwrs-logo.svg") center / contain no-repeat;
}
.content table { margin-inline: 0; }
.content th { text-align: start; }
.content thead:not(:has(th:not(:empty))) { display: none; }
.content table:not(:has(th:not(:empty))) { width: 100%; }
.content table:not(:has(th:not(:empty))) td:first-child { width: 35%; }
"""

MERMAID = """\
(() => {
  const blocks = document.querySelectorAll("code.language-mermaid");
  if (!blocks.length || !window.mermaid) return;
  const dark = ["navy", "coal", "ayu"].some((t) => document.documentElement.classList.contains(t));
  mermaid.initialize({ startOnLoad: false, theme: dark ? "dark" : "default" });
  for (const code of blocks) {
    const box = document.createElement("pre");
    box.className = "mermaid";
    box.style.background = "none";
    box.textContent = code.textContent;
    code.parentElement.replaceWith(box);
  }
  mermaid.run();
})();
"""


def build(out, ref):
    out = Path(out).resolve()
    if out.exists():
        raise SystemExit(f"{out} exists")
    book, page_of = pages()
    version = re.search(r'^version = "(.+?)"', read("Cargo.toml"), re.M).group(1)
    name = "flwrs" if ref == "main" else f"flwrs {version}"
    with tempfile.TemporaryDirectory() as folder:
        folder = Path(folder)
        summary = ["# Summary", ""]
        for section, entries in book:
            if section:
                summary += ["", f"# {section}", ""]
            for document, page, level, label in entries:
                file = folder / "src" / page
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text(rewrite(document, page_of, ref), encoding="utf-8")
                bullet = f"{'  ' * level}- " if section else ""
                summary.append(f"{bullet}[{label}]({page})")
        (folder / "src/SUMMARY.md").write_text("\n".join(summary) + "\n", encoding="utf-8")
        # mdBook puts its own icon where a book has none.
        (folder / "theme").mkdir()
        shutil.copy(ROOT / LOGO, folder / "theme/favicon.svg")
        shutil.copy(ROOT / LOGO, folder / "src" / LOGO)
        (folder / "site.css").write_text(STYLE)
        scripts = []
        if os.environ.get("MERMAID"):
            shutil.copy(os.environ["MERMAID"], folder / "mermaid.min.js")
            (folder / "diagrams.js").write_text(MERMAID)
            scripts = ["mermaid.min.js", "diagrams.js"]
        (folder / "book.toml").write_text(f"""\
[book]
title = "{name}"
language = "en"
[build]
create-missing = false
[output.html]
site-url = "/flwrs/docs/"
git-repository-url = "{REPO}"
no-section-label = true
additional-css = ["site.css"]
additional-js = {json.dumps(scripts)}
[output.html.fold]
enable = true
[output.html.playground]
runnable = false
""")
        mdbook = os.environ.get("MDBOOK", "mdbook")
        subprocess.run([mdbook, "build", str(folder), "--dest-dir", str(out)], check=True)
    return check_book(out)


def check_book(out):
    """The finished pages' links to each other: mdBook makes its anchors itself."""
    text = {p.relative_to(out).as_posix(): p.read_text(encoding="utf-8")
            for p in out.rglob("*.html")}
    ids = {name: set(re.findall(r"\bid=\"([^\"]+)\"", html)) for name, html in text.items()}
    problems = []
    for name, html in text.items():
        if name in ("print.html", "404.html", "toc.html"):
            continue
        main = html[html.find("<main>"):html.find("</main>")]
        for target in re.findall(r"<a [^>]*href=\"([^\"]+)\"", main):
            if re.match(r"[a-z]+:", target):
                continue
            path, _, anchor = target.partition("#")
            path = posixpath.normpath(posixpath.join(posixpath.dirname(name), path)) if path else name
            if path not in text:
                problems.append(f"{name}: {target}: no such page")
            elif anchor and unquote(anchor) not in ids[path]:
                problems.append(f"{name}: {target}: no such heading")
    for problem in problems:
        print(problem, file=sys.stderr)
    print(f"{len(text)} pages, {len(problems)} broken links")
    return not problems


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check")
    building = commands.add_parser("build")
    building.add_argument("out")
    building.add_argument("--ref", default="main")
    args = parser.parse_args()
    ok = check() if args.command == "check" else build(args.out, args.ref)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
