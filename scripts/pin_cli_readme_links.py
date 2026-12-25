#!/usr/bin/env python3
"""Rewrite relative docs/ links in the CLI README to tag-pinned absolute URLs.

`crates/voyager-cli/README.md` uses relative `docs/` links so GitHub renders them
from the repository checkout. crates.io, PyPI and the CLI release archives cannot
resolve relative links, so every packaging path runs this script to rewrite its
copy of the README with absolute links pinned to the release tag.
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_README = REPO_ROOT / "crates" / "voyager-cli" / "README.md"
DEFAULT_REPO = "tanishq-kumar/voyager"
DOCS_PREFIX = "crates/voyager-cli/docs/"
INLINE_DOCS_RE = re.compile(r"(?P<open>!?\[[^\]]*\]\()(?P<rel>(?:\./)?docs/)")
RELATIVE_DOCS_RE = re.compile(
    r"(?:\]\(\s*<?|^\s*\[[^\]]+\]:\s*<?|(?:href|src)\s*=\s*[\"']\s*)"
    r"(?:(?:\.{1,2})/)*docs/",
    re.MULTILINE,
)
DOCS_URL_RE = re.compile(rf"https?://[^\s)\"'<>]+?/{re.escape(DOCS_PREFIX)}")


class ReadmeLinkError(ValueError):
    """Raised when the README contains a relative docs/ link the rewrite cannot pin."""


def find_relative_docs_links(text: str) -> list[re.Match[str]]:
    """Return every markdown/HTML docs/ link target that is relative."""
    return list(RELATIVE_DOCS_RE.finditer(text))


def pinned_prefixes(repo: str, tag: str) -> tuple[str, str]:
    """Return the raw and blob URL prefixes for the CLI crate docs at a release tag."""
    if not repo or "/" not in repo or any(char.isspace() for char in repo):
        raise ValueError(f"invalid repository name: {repo!r}")
    if not tag or any(char.isspace() for char in tag):
        raise ValueError(f"invalid release tag: {tag!r}")
    raw = f"https://raw.githubusercontent.com/{repo}/{tag}/{DOCS_PREFIX}"
    blob = f"https://github.com/{repo}/blob/{tag}/{DOCS_PREFIX}"
    return raw, blob


def pin_links(text: str, repo: str, tag: str) -> tuple[str, int, int]:
    """Rewrite relative docs/ images and links to absolute tag-pinned URLs."""
    raw, blob = pinned_prefixes(repo, tag)
    counts = {"image": 0, "link": 0}

    def replace(match: re.Match[str]) -> str:
        opener = match.group("open")
        if opener.startswith("!"):
            counts["image"] += 1
            prefix = raw
        else:
            counts["link"] += 1
            prefix = blob
        return opener + prefix

    rewritten = INLINE_DOCS_RE.sub(replace, text)
    leftover = find_relative_docs_links(rewritten)
    if leftover:
        raise ReadmeLinkError(
            f"{len(leftover)} relative docs/ link(s) left after rewriting; "
            "use inline markdown links instead of reference or HTML links"
        )
    return rewritten, counts["image"], counts["link"]


def check_pinned_links(text: str, repo: str, tag: str) -> list[str]:
    """Return human-readable failures for relative or unpinned docs/ links."""
    raw, blob = pinned_prefixes(repo, tag)
    errors: list[str] = []
    for match in find_relative_docs_links(text):
        line = text.count("\n", 0, match.start()) + 1
        errors.append(f"line {line}: relative docs/ link: {match.group(0)!r}")
    for match in DOCS_URL_RE.finditer(text):
        url_prefix = match.group(0)
        if not url_prefix.startswith((raw, blob)):
            line = text.count("\n", 0, match.start()) + 1
            errors.append(f"line {line}: docs link is not pinned to {repo}@{tag}: {url_prefix}")
    return errors


def _read_text(path: Path) -> str:
    with path.open("r", encoding="utf-8", newline="") as handle:
        return handle.read()


def _write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="") as handle:
        handle.write(text)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo",
        default=os.environ.get("GITHUB_REPOSITORY", DEFAULT_REPO),
        help="GitHub owner/repo used for the absolute link base (default: $GITHUB_REPOSITORY or %(default)s)",
    )
    parser.add_argument(
        "--tag",
        default=os.environ.get("GITHUB_REF_NAME"),
        help="release tag pinned in the URLs (default: $GITHUB_REF_NAME)",
    )
    parser.add_argument(
        "--readme",
        type=Path,
        default=DEFAULT_README,
        help="README to rewrite or check (default: crates/voyager-cli/README.md)",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="write the rewritten README here instead of modifying --readme in place",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="fail if --readme keeps any relative or unpinned docs/ link; do not write",
    )
    args = parser.parse_args(argv)

    if not args.tag:
        parser.error("--tag is required (or set GITHUB_REF_NAME)")
    if args.check and args.output is not None:
        parser.error("--check cannot be combined with --output")

    try:
        text = _read_text(args.readme)
    except OSError as exc:
        print(f"[FAIL] cannot read {args.readme}: {exc}", file=sys.stderr)
        return 1

    if args.check:
        try:
            errors = check_pinned_links(text, args.repo, args.tag)
        except ValueError as exc:
            print(f"[FAIL] {args.readme}: {exc}", file=sys.stderr)
            return 1
        if errors:
            for error in errors:
                print(f"[FAIL] {args.readme}: {error}", file=sys.stderr)
            return 1
        print(
            f"[PASS] {args.readme} has only tag-pinned absolute docs/ links ({args.repo}@{args.tag})"
        )
        return 0

    try:
        rewritten, images, links = pin_links(text, args.repo, args.tag)
    except ValueError as exc:
        print(f"[FAIL] {args.readme}: {exc}", file=sys.stderr)
        return 1

    destination = args.output or args.readme
    try:
        _write_text(destination, rewritten)
    except OSError as exc:
        print(f"[FAIL] cannot write {destination}: {exc}", file=sys.stderr)
        return 1
    print(
        f"Pinned {images} image(s) and {links} link(s) in {args.readme} -> {destination} "
        f"to {args.tag}."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
