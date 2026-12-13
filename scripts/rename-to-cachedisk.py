#!/usr/bin/env python3
"""Renames nasdisk to $disk (said "cache disk") across the repository.

    python3 scripts/rename-to-cachedisk.py [--check]

The display name is "$disk"; everything people type or that the system
stores is "cachedisk": the program, crates, services, folders, release files
and the repository. The script is mechanical and deterministic, so a branch
that was cut before the rename can convert itself by running it on its own
tip (see "Renaming an older branch" below). The commits after the one it made
are hand-written: the `names` setting, the display name in the app and in
Windows, and `cachedisk migrate`.

What it does, on the files git tracks:

- Moves every path with "nasdisk" in it (crates/nasdisk -> crates/cachedisk,
  crates/nasdisk-engine -> crates/cachedisk-engine).
- Runs `cargo fmt` on both workspaces (the root and app/) when cargo is
  there, since longer names move some lines past the width, and has cargo
  write their lock files back in its own order (crate names sort
  differently now; the versions stay as they are).
- In Markdown prose, "nasdisk" as a word becomes "\\$disk" (the backslash
  keeps GitHub from reading two dollar signs as maths; it shows as "$disk").
  In raw HTML, from a line that starts with a tag to the next blank line,
  it becomes "$disk", and inside <code> it becomes "cachedisk".
- Everywhere else (code, code spans and blocks, paths, file names, URLs,
  scripts, workflows): org.nasdisk. -> io.github.zaidqureshi.cachedisk.
  (launchd labels), nasdisk -> cachedisk, Nasdisk -> Cachedisk,
  NASDISK_ -> CACHEDISK_, and "FOR NASDISK" in the trial scripts' warnings.

What it leaves alone, because drives and other systems already store it:

- The served disk's SCSI vendor, product and serial prefix (NASDISK,
  "nasdisk", NASDISK...), and the Linux NBD backend id ("nasdisk:NAME:VOLUME"):
  drives set up before the rename keep them, through the `names` setting.
- The on-disk magic numbers ("nasdisk image", "nasdisk cache", "nasdisk map",
  "nasdisk log") of volumes, caches and write logs.
- The NAS lock file and mutex (nasdisk-nas-*), so that old and new programs
  see each other's locks.
- The Azure Artifact Signing account and profile, which are called nasdisk.
- CHANGELOG.md, whose old entries are history.

Renaming an older branch: merge the last main before the rename into it,
run this script on it, commit, then `git merge -s ours <the rename commit>`
and merge main as usual.
"""

import argparse
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SELF = Path(__file__).resolve().relative_to(ROOT).as_posix()
SKIP = {SELF, "CHANGELOG.md"}

# Spans that keep the old name, wherever they appear. Order does not matter.
FROZEN = [
    r"(?<!FOR )NASDISK(?!_)[A-Z0-9]*",                            # SCSI vendor, serials
    r"Prod_nasdisk",                                              # Windows device ids
    r'product: "nasdisk"\.into\(\)',                              # SCSI product
    r'b"nasdisk (?:image|cache|map|log)',                         # on-disk magic
    r"magic `nasdisk log`",                                       # ... as documented
    r'(?<=["(`^])nasdisk:(?=[A-Za-z{$*"])',                       # NBD backend id
    r'(?<=\\")nasdisk:(?=[A-Za-z{$*])',                           # ... in a udev rule
    r"nasdisk-nas-(?=\{)",                                        # NAS lock file and mutex
    r"SIGNING_(?:ACCOUNT|PROFILE): nasdisk",                      # Azure signing names
]
FROZEN_RE = re.compile("|".join(f"(?:{p})" for p in FROZEN))

CODE_RULES = [
    (re.compile(r"org\.nasdisk\."), "io.github.zaidqureshi.cachedisk."),
    (re.compile(r"nasdisk"), "cachedisk"),
    (re.compile(r"Nasdisk"), "Cachedisk"),
    (re.compile(r"NASDISK_"), "CACHEDISK_"),
    (re.compile(r"FOR NASDISK\b"), "FOR CACHEDISK"),
]
# "nasdisk" as a word in prose: not part of a path, file name, URL or identifier.
PROSE_WORD = re.compile(r"(?<![\w./\\$-])[Nn]asdisk(?![\w-]|\.\w)")


def protect(text):
    saved = []

    def keep(m):
        saved.append(m.group(0))
        return f"\x00{len(saved) - 1}\x00"

    return FROZEN_RE.sub(keep, text), saved


def restore(text, saved):
    return re.sub(r"\x00(\d+)\x00", lambda m: saved[int(m.group(1))], text)


def code(text):
    text, saved = protect(text)
    for rx, new in CODE_RULES:
        text = rx.sub(new, text)
    return restore(text, saved)


def prose(text, dollar):
    text, saved = protect(text)
    text = PROSE_WORD.sub(dollar, text)
    for rx, new in CODE_RULES:
        text = rx.sub(new, text)
    return restore(text, saved)


def markdown(text):
    # fence: the fence of the code block we are in; span: the backticks that
    # opened a code span that goes on to the next line.
    # html: in an HTML block, which lasts up to the next blank line.
    out, fence, span, html = [], None, None, None
    for line in text.splitlines(keepends=True):
        m = re.match(r"\s*(`{3,}|~{3,})", line)
        if fence:
            out.append(code(line))
            if m and m.group(1)[0] == fence[0] and len(m.group(1)) >= len(fence):
                fence = None
            continue
        if m and span is None:
            fence = m.group(1)
            out.append(code(line))
            continue
        if not line.strip():
            span = html = None  # a code span, or an HTML block, ends with its paragraph
        if span is None and (html or line.lstrip().startswith("<")):
            # Raw HTML: no Markdown inside, so no backslash; <code> keeps
            # the program's name.
            html = True
            parts = re.split(r"(<code>.*?</code>)", line)
            out.append("".join(code(t) if t.startswith("<code>") else prose(t, "$disk") for t in parts))
            continue
        # Code spans keep the program's name; the rest is prose.
        parts, pos = [], 0
        for run in re.finditer(r"`+", line):
            if span is None:
                parts.append((prose, line[pos:run.start()]))
                span, pos = run.group(0), run.start()
            elif run.group(0) == span:
                parts.append((code, line[pos:run.end()]))
                span, pos = None, run.end()
        parts.append((code if span else prose, line[pos:]))
        out.append("".join(f(t) if f is code else f(t, r"\\$disk") for f, t in parts))
    return "".join(out)


def tracked():
    names = subprocess.run(["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True).stdout
    return [n for n in names.decode().split("\0") if n]


def main():
    ap = argparse.ArgumentParser(description="Rename nasdisk to $disk / cachedisk.")
    ap.add_argument("--check", action="store_true", help="list what would change, change nothing")
    args = ap.parse_args()

    changed = 0
    for name in tracked():
        if name in SKIP:
            continue
        path = ROOT / name
        data = path.read_bytes()
        if b"\0" in data:
            continue  # pictures, fonts
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            continue
        new = markdown(text) if name.endswith(".md") else code(text)
        if new != text:
            changed += 1
            if args.check:
                print("would change", name)
            else:
                path.write_bytes(new.encode("utf-8"))

    moves = sorted({p for n in tracked() for p in parents(n) if "nasdisk" in p.rsplit("/", 1)[-1]}, key=len)
    for old in moves:
        new = "/".join(code(c) for c in old.split("/"))
        if args.check:
            print("would move", old, "->", new)
        elif (ROOT / old).exists():
            subprocess.run(["git", "mv", old, new], cwd=ROOT, check=True)
    if not args.check and shutil.which("cargo"):
        for manifest in ("Cargo.toml", "app/Cargo.toml"):
            subprocess.run(["cargo", "fmt", "--all", "--manifest-path", manifest], cwd=ROOT, check=True)
            # Writes Cargo.lock in cargo's order. Offline, and only the
            # workspace's own crates: no other version changes.
            subprocess.run(
                ["cargo", "update", "--workspace", "--offline", "--quiet", "--manifest-path", manifest],
                cwd=ROOT,
                check=True,
            )
    print(f"{changed} files changed, {len(moves)} paths moved" + (" (check only)" if args.check else ""))


def parents(name):
    parts = name.split("/")
    return ["/".join(parts[: i + 1]) for i in range(len(parts))]


if __name__ == "__main__":
    sys.exit(main())
