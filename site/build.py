#!/usr/bin/env python3
"""Builds the project website into a folder of static files.

    python3 site/build.py [--out _site]

The home page is site/templates/index.html. The docs pages are made from
the Markdown files in docs/ (and CHANGELOG.md, SECURITY.md), so the repo
stays the one place they are written. Links between those files become
links between pages; links to anything else in the repo go to GitHub.

Needs markdown-it-py (site/requirements.txt). The pages use no JavaScript,
set no cookies and load nothing from other sites.
"""

import argparse
import html
import os
import posixpath
import re
import shutil
import sys
import tomllib
from pathlib import Path

from markdown_it import MarkdownIt

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "site"

# The name people type. The display name is "$disk" (said "cache disk").
COMMAND = "cachedisk"
# The repository, as owner/name. GitHub Actions sets GITHUB_REPOSITORY.
REPO = os.environ.get("GITHUB_REPOSITORY", "ZaidQureshi/cachedisk")

# The docs pages: (group, [(slug, source, section, menu title)]). `section`
# takes one "## " section of the source as the whole page.
DOCS = [
    ("Get started", [
        ("install", "docs/install.md", None, "Install on Windows"),
        ("linux", "docs/linux.md", None, "Install on Linux"),
        ("macos", "docs/macos.md", None, "Install on macOS"),
        ("disk", "docs/disk.md", None, "A drive on a local disk"),
        ("nbd", "docs/nbd.md", None, "A drive on an NBD export"),
    ]),
    ("How it works", [
        ("backends", "docs/backends.md", None, "Backends"),
        ("write-back", "docs/write-back.md", None, "Write-back"),
        ("hardening", "docs/hardening.md", None, "Outages, restarts and shutdowns"),
        ("performance", "docs/performance.md", None, "Performance"),
    ]),
    ("Project", [
        ("verify", "docs/releasing.md", "Checking a release", "Checking a download"),
        ("changelog", "CHANGELOG.md", None, "Changelog"),
        ("security", "SECURITY.md", None, "Security policy"),
    ]),
]

DOWNLOAD_ICON = (
    '<svg aria-hidden="true" width="18" height="18" viewBox="0 0 24 24" fill="none" '
    'stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">'
    '<path d="M12 4v11"></path><path d="M7 11l5 5 5-5"></path><path d="M5 20h14"></path></svg>'
)


def fill(template, values):
    """Replaces each {{name}} in one pass, so filled-in text is never re-read."""

    def one(m):
        key = m.group(1)
        if key not in values:
            raise KeyError(f"no value for {{{{{key}}}}}")
        return values[key]

    return re.sub(r"\{\{(\w+)\}\}", one, template)


def template(name):
    return (SITE / "templates" / name).read_text(encoding="utf-8")


def charts():
    """The performance charts, inlined: {{chart_game_read}} is
    docs/perf/game-read.svg, which scripts/perf-charts.py draws with colours
    for both light and dark mode."""
    out = {}
    for f in sorted((ROOT / "docs" / "perf").glob("*.svg")):
        if f.stem.endswith(("-light", "-dark")):
            continue
        out["chart_" + f.stem.replace("-", "_")] = f.read_text(encoding="utf-8")
    return out


def version():
    cargo = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    ws = cargo.get("workspace", {}).get("package", {})
    return ws.get("version") or cargo.get("package", {}).get("version", "")


def slugify(text, seen):
    """GitHub's heading anchors: lower case, punctuation dropped, spaces to '-'."""
    s = re.sub(r"[^\w\- ]", "", text.strip().lower()).replace(" ", "-")
    n = seen.get(s, 0)
    seen[s] = n + 1
    return s if n == 0 else f"{s}-{n}"


def plain(inline):
    """An inline token's text as it reads: "\\$disk" reads as "$disk"."""
    kids = inline.children or []
    return "".join(" " if k.type in ("softbreak", "hardbreak") else k.content for k in kids
                   if k.type in ("text", "code_inline", "softbreak", "hardbreak")) or inline.content


def take_section(markdown, heading):
    """The "## heading" section of a Markdown text, as a page of its own."""
    lines = markdown.splitlines()
    try:
        start = lines.index(f"## {heading}")
    except ValueError:
        sys.exit(f"build.py: no section '## {heading}'")
    body = []
    for line in lines[start + 1:]:
        if line.startswith("## ") or line.startswith("# "):
            break
        body.append(line)
    return "\n".join(body)


class Site:
    def __init__(self, out):
        self.out = out
        self.charts = charts()
        self.repo_url = f"https://github.com/{REPO}"
        self.releases_url = f"{self.repo_url}/releases/latest"
        # Where each repo file (and section) is published: "docs/linux.md" -> "docs/linux/".
        self.pages = {}
        self.titles = {}
        for _, items in DOCS:
            for slug, src, section, menu in items:
                key = src if section is None else f"{src}#{slugify(section, {})}"
                self.pages[key] = f"docs/{slug}/"
                if section is None:
                    self.titles[src] = menu
        self.pages["README.md"] = ""
        # Readers who follow a link to the release notes want the part about checking a download.
        self.pages.setdefault("docs/releasing.md", "docs/verify/")
        self.titles.setdefault("docs/releasing.md", "Checking a download")
        self.md = MarkdownIt("commonmark", {"html": False, "typographer": False}).enable("table")

    def common(self, root):
        return {
            "root": root,
            "repo_url": self.repo_url,
            "releases_url": self.releases_url,
            "download_icon": DOWNLOAD_ICON,
            "cmd": COMMAND,
            "version": html.escape(version()),
            **self.charts,
        }

    def page(self, path, title, description, body, docs_current=False, root=None):
        if root is None:
            root = "../" * path.count("/")
        values = self.common(root)
        values.update(
            title=html.escape(title),
            description=html.escape(description),
            docs_current=' aria-current="page"' if docs_current else "",
            body=fill(body, values),
            band=fill(template("band.html"), values),
        )
        out = self.out / path
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(fill(template("base.html"), values), encoding="utf-8")

    def link(self, href, src, here):
        """Rewrites a link found in repo file `src`, for the page at `here`."""
        if re.match(r"^[a-z][a-z0-9+.-]*:", href, re.I) or href.startswith("#") or href.startswith("//"):
            return href
        path, _, frag = href.partition("#")
        target = posixpath.normpath(posixpath.join(posixpath.dirname(src), path))
        for key in (f"{target}#{frag}", target):
            if key in self.pages:
                rel = posixpath.relpath(self.pages[key] or ".", here) + "/"
                return rel + (f"#{frag}" if frag and key == target else "")
        return f"{self.repo_url}/blob/main/{target}" + (f"#{frag}" if frag else "")

    def render(self, markdown, src, here):
        tokens = self.md.parse(markdown)
        seen, title = {}, None
        for i, tok in enumerate(tokens):
            if tok.type == "heading_open":
                text = plain(tokens[i + 1])
                tok.attrSet("id", slugify(text, seen))
                if tok.tag == "h1" and title is None:
                    title = text
            if tok.type == "inline" and tok.children:
                kids = tok.children
                for j, child in enumerate(kids):
                    if child.type != "link_open":
                        continue
                    href = child.attrGet("href")
                    child.attrSet("href", self.link(href, src, here))
                    # A link that reads as its file name ("linux.md") reads as its page's title.
                    text = kids[j + 1] if j + 1 < len(kids) else None
                    if text is not None and text.type in ("text", "code_inline"):
                        menu = self.titles.get(posixpath.normpath(posixpath.join(posixpath.dirname(src), text.content)))
                        if menu and text.content == href.split("#")[0]:
                            text.type, text.content = "text", menu
        return self.md.renderer.render(tokens, self.md.options, {}), title

    def docs_nav(self, current):
        parts = []
        for group, items in DOCS:
            links = []
            for slug, _, _, menu in items:
                cur = ' aria-current="page"' if slug == current else ""
                links.append(f'<a href="../{slug}/"{cur}>{html.escape(menu)}</a>')
            parts.append(f'<div>\n<p class="eyebrow">{html.escape(group)}</p>\n' + "\n".join(links) + "\n</div>")
        return "\n".join(parts)

    def build(self):
        if self.out.exists():
            shutil.rmtree(self.out)
        shutil.copytree(SITE / "static", self.out)
        # The icon's source is docs/icon.svg, which the app's code writes; the
        # copy in static/ stands in for it until then. The PNGs are the app's
        # own whole-pixel drawings at 32 and 180 px.
        icon = ROOT / "docs" / "icon.svg"
        if icon.exists():
            shutil.copyfile(icon, self.out / "icon.svg")

        self.page(
            "index.html",
            "$disk: the capacity of your NAS, at the speed of your SSD",
            "$disk gives your computer one local disk stored on your NAS, "
            "with a local SSD as a transparent read and write cache. Free and open source.",
            template("index.html"),
        )

        flat = [(g, item) for g, items in DOCS for item in items]
        for n, (group, (slug, src, section, menu)) in enumerate(flat):
            text = (ROOT / src).read_text(encoding="utf-8")
            if section:
                text = f"# {menu}\n\n" + take_section(text, section)
            here = f"docs/{slug}/"
            content, title = self.render(text, src, here)
            nxt = ""
            if n + 1 < len(flat):
                nslug, nmenu = flat[n + 1][1][0], flat[n + 1][1][3]
                nxt = f'<a class="navlink underlined" href="../{nslug}/">Next: {html.escape(nmenu)}</a>'
            body = fill(template("doc.html"), {
                "docs_nav": self.docs_nav(slug),
                "group": html.escape(group),
                "content": content,
                "source_url": f"{self.repo_url}/blob/main/{src}",
                "next": nxt,
            })
            self.page(f"{here}index.html", f"{title or menu} · $disk", menu, body, docs_current=True)

        # /docs/ itself opens the first guide.
        first = flat[0][1][0]
        (self.out / "docs" / "index.html").write_text(
            '<!doctype html>\n<html lang="en">\n<head>\n<meta charset="utf-8">\n'
            f'<meta http-equiv="refresh" content="0; url={first}/">\n'
            f'<link rel="canonical" href="{first}/">\n<title>$disk docs</title>\n</head>\n'
            f'<body><p><a href="{first}/">$disk docs</a></p></body>\n</html>\n',
            encoding="utf-8",
        )

        self.page(
            "404.html",
            "Page not found · $disk",
            "Page not found.",
            '<main id="content" class="wrap section section-last">\n<div class="section-head">\n'
            '<p class="eyebrow">404</p>\n<h2>There is no page here.</h2>\n'
            '<p class="body2">Try the <a class="underlined" href="{{root}}">home page</a> '
            'or the <a class="underlined" href="{{root}}docs/">docs</a>.</p>\n</div>\n</main>',
            # GitHub Pages serves 404.html at any depth, so its links start at the site's root.
            root=os.environ.get("SITE_ROOT", f"/{REPO.split('/')[1].lower()}/"),
        )


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--out", default=str(ROOT / "_site"), help="output folder (default _site)")
    args = ap.parse_args()
    Site(Path(args.out)).build()
    print(f"built {args.out}")


if __name__ == "__main__":
    main()
