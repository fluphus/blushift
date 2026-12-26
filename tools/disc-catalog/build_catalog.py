"""Build the pinned offline disc guide using Python 3.10+ and the standard library.

By default this streams the upstream gzip archive without extracting any files.
For an offline rebuild, use --archive with the same codeload .tar.gz or .tar.
The digest covers only the selected source files, independent of tar headers,
compression, traversal order, cover art and other unrelated files.

The archive contains one JSON object with a line per disc, plus a size index.
BSGUIDE1 starts with a little-endian u32 count. Each record contains the
uncompressed UTF-8 offset, byte length and number of sizes (three u32s),
then sorted unique u64 byte sizes for the timed sources on that disc.
The original MIT license and the sizes and SHA-256 hashes of the generated
assets are written alongside the ZIP.
"""

from __future__ import annotations

import argparse
from collections import Counter
import gzip
import hashlib
import io
import json
from pathlib import Path
import re
import struct
import tarfile
import unicodedata
import urllib.request
import zipfile

VERSION = 1
COMMIT = "10dc4000c6bbe14d8c493ec186b5cfecdff9153c"
URL = f"https://codeload.github.com/TheDiscDb/data/tar.gz/{COMMIT}"
ROOT = f"data-{COMMIT}/"
OUTPUT = Path(__file__).resolve().parents[2] / "crates/blushift-engine/data/disc-catalog"
# SHA-256 over sorted UTF-8 relative path, NUL, raw SHA-256 digest triples.
INPUT_DIGEST = "4693db6e1b5ddda05596e0dc9a30d9912793dd3bcfed73f111bbd1a467680113"
MAX_RECORD = 4 * 1024 * 1024
MAX_CHAPTER = 4096
DISC = re.compile(r"data/(movie|series|sets)/([^/]+)/([^/]+)/disc([0-9]+)\.json")
BOX = re.compile(r"data/sets/[^/]+/boxset\.json")
SOURCE = re.compile(r"(?:[0-9]{5}\.(?:mpls(?:\([0-9]+\))?|m2ts)|[0-9]+)")
FORMATS = {"blu-ray": "Blu-ray", "uhd": "UHD", "dvd": "DVD"}

# Slashes within a curated label (e.g. "Opening / Main Titles") are meaningful.
# Exclude local paths, URLs, markup, control characters and machine identifiers.
UNSAFE = re.compile(
    r"[\x00-\x1f\x7f-\x9f\\\u200b-\u200f\u202a-\u202e\u2066-\u2069\ufeff\ufffd]"
    r"|^(?:/|~/|[a-z]:/|\.\.?/|file:|javascript:|data:)|(?:^|/)\.\.(?:/|$)|://|\bwww\.|<[^>]+>"
    r"|(?:^|\s)[a-z]:/|\b[0-9a-f]{16,}\b|^[0-9]{5}\.(?:m2ts|mpls)(?:\(\d+\))?$",
    re.IGNORECASE,
)
PLACEHOLDER = re.compile(
    r"(?:ch(?:ap(?:ter)?)?|track|scene|segment|title|section|episode|ep|part|pt|clip|act|"
    r"kapitel|chapitre|cap[ií]tulo|チャプター|章节|章節)"
    r"(?:[\s._:#-]*\d[\d .,:/_-]*|[\s._:#-]+(?:[ivxlcdm]+|one|two|three|four|five|six|seven|eight|nine|ten))"
    r"|s\d+e\d+(?:-e?\d+)?"
    r"|第\s*[零〇一二三四五六七八九十百千\d]+\s*[章节節回]"
    r"|(?:time\s*)?\d+(?::\d+){1,2}(?:[.,]\d+)?"
    r"|(?:empty|blank|missing|untitled|unknown|unnamed|no name|no title|placeholder|"
    r"null|none|n/?a|tbd|chapter|title|未命名|无标题|無標題)(?: chapter)?",
    re.IGNORECASE,
)
MEDIA_FILE = re.compile(r"\.(?:mpls|m2ts|mkv|mp4|avi|mov|vob|iso|txt|log|srt|xml|json|jpg|png)$", re.I)


def label(value: object) -> str:
    if not isinstance(value, str):
        return ""
    text = value.strip()
    if not text or len(text) > 256 or UNSAFE.search(text):
        return ""
    return " ".join(text.split())


def chapter_label(value: object) -> str:
    text = label(value)
    bare = unicodedata.normalize("NFKC", text).strip(" \t.{}[]()<>_-#:")
    if (not any(c.isalpha() for c in bare) or PLACEHOLDER.fullmatch(bare)
            or MEDIA_FILE.search(text)):
        return ""
    return text


def chapters(items: list[dict]) -> list[str]:
    """Use the source's 1-based indices. Keep holes, including trailing ones."""
    names = {}
    for item in items:
        index = item.get("Index")
        if type(index) is not int or not 1 <= index <= MAX_CHAPTER:
            raise ValueError("Invalid chapter index")
        if index in names:
            raise ValueError("Duplicate chapter index")
        names[index] = chapter_label(item.get("Title"))
    if not any(names.values()):
        return []
    return [names.get(i, "") for i in range(1, max(names) + 1)]


def seconds(value: str) -> int:
    if not value:
        return 0
    if not re.fullmatch(r"[0-9]+:[0-5][0-9]:[0-5][0-9]", value):
        raise ValueError("Invalid title duration")
    h, m, s = map(int, value.split(":"))
    return h * 3600 + m * 60 + s


def title_record(raw: dict) -> dict | None:
    source = raw.get("SourceFile", "")
    if not SOURCE.fullmatch(source):
        # Upstream includes AppleDouble ._*.m2ts metadata as apparent clips.
        return None
    out = {"source": source}
    segments = raw.get("SegmentMap", "")
    # Ignore truncated maps ending in "..." to avoid matching partial sequences.
    if re.fullmatch(r"[0-9(),/-]+", segments) and not segments.startswith("/"):
        out["segments"] = segments
    duration = seconds(raw.get("Duration", ""))
    if duration:
        out["duration"] = duration
    size = raw.get("Size")
    if type(size) is int and 0 < size < (1 << 64):
        out["size"] = size
    item = raw.get("Item")
    if not item:
        return out
    kind = item.get("Type", "")
    if re.fullmatch(r"[A-Za-z]+", kind):
        out["type"] = kind
    # Some contributors supplied a container filename as the item title.
    name = item.get("Title") or ""
    name = label(name.replace(" \\ ", " / "))
    name = re.sub(r"(?:\s*\[\d+p\])?\.mkv$", "", name, flags=re.I)
    if name and name.casefold() not in {"blank", "placeholder", "unknown"}:
        out["name"] = name
    for field in ("Season", "Episode"):
        if number := label(item.get(field)):
            out[field.lower()] = number
    if names := chapters(item.get("Chapters") or []):
        out["chapters"] = names
    return out


def disc_record(match: re.Match, raw: dict) -> dict:
    _, work, release, number = match.groups()
    disc = {
        "name": label(work),
        "release": label(release),
        "disc": label(raw.get("Name")) or f"Disc {int(number)}",
        "format": FORMATS[raw["Format"].lower()],
    }
    if not disc["name"] or not disc["release"]:
        raise ValueError("Invalid work or release label")
    for key, field, pattern in (
        ("hash", "ContentHash", r"(?:mkv:)?(?:[0-9a-f]{16}|[0-9a-f]{32})"),
        ("id", "GlobalDiscId", r"(?:[0-9a-f]{32}|[0-9a-f]{40})"),
    ):
        value = raw.get(field, "")
        if re.fullmatch(pattern, value, re.I):
            disc[key] = value
    disc["titles"] = [t for entry in raw["Titles"] if (t := title_record(entry))]
    return disc


def compact(obj: object) -> bytes:
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")


def encode_disc(disc: dict) -> tuple[bytes, bytes]:
    sizes = sorted({t["size"] for t in disc["titles"]
                    if t.get("source") and t.get("duration", 0) > 0 and t.get("size", 0) > 0})
    return compact(disc), struct.pack(f"<{len(sizes)}Q", *sizes)


def read_source(stream) -> tuple[dict, bytes, Counter, str]:
    """Read only the MIT license and actual tables. Never unpack a tar path."""
    digests, rows, counts = {}, {}, Counter()
    license_bytes = b""
    with tarfile.open(fileobj=stream, mode="r|", bufsize=1024 * 1024) as tar:
        for entry in tar:
            if not entry.isfile() or not entry.name.startswith(ROOT):
                continue
            path = entry.name[len(ROOT):]
            match = DISC.fullmatch(path)
            if not match and path != "LICENSE" and not BOX.fullmatch(path):
                continue
            if path in digests or not 0 < entry.size <= MAX_RECORD:
                raise ValueError(f"Duplicate or invalid source record: {path}")
            with tar.extractfile(entry) as fp:
                data = fp.read()
            digests[path] = hashlib.sha256(data).digest()
            if path == "LICENSE":
                license_bytes = data
                continue
            raw = json.loads(data)
            if not match:
                # This snapshot's box sets only link already listed discs.
                # Fail explicitly if a future one embeds actual title tables.
                if any("Titles" in d for d in raw["Discs"]):
                    raise ValueError("Unexpected embedded box set title table")
                counts["box_sets"] += 1
                counts["box_set_references"] += len(raw["Discs"])
                continue
            disc = disc_record(match, raw)
            rows[path] = encode_disc(disc)
            counts[match[1] + "_discs"] += 1
            counts[disc["format"] + "_discs"] += 1
            counts["discs"] += 1
            titles = disc["titles"]
            counts["titles"] += len(titles)
            counts["indexed_sizes"] += len(rows[path][1]) // 8
            counts["excluded_sources"] += len(raw["Titles"]) - len(titles)
            counts["empty_discs"] += not titles
            for t in titles:
                counts["episode_titles"] += t.get("type") == "Episode"
                counts["named_titles"] += "name" in t
                if "chapters" in t:
                    counts["titles_with_chapters"] += 1
                    counts["named_chapters"] += sum(bool(n) for n in t["chapters"])
    if not license_bytes or not rows:
        raise ValueError("Missing upstream license or disc records at pinned commit")
    digest = hashlib.sha256()
    for path in sorted(digests):
        digest.update(path.encode("utf-8") + b"\0" + digests[path])
    return rows, license_bytes, counts, digest.hexdigest()


def payloads(rows: dict) -> tuple[bytes, bytes]:
    # Write the JSON as bytes so offsets remain correct for non-ASCII labels.
    catalog, index = io.BytesIO(), io.BytesIO()
    catalog.write(b'{"version":%d,"commit":"%s","discs":[\n' % (VERSION, COMMIT.encode("ascii")))
    index.write(struct.pack("<8sI", b"BSGUIDE1", len(rows)))
    for i, path in enumerate(sorted(rows)):
        line, sizes = rows[path]
        index.write(struct.pack("<III", catalog.tell(), len(line), len(sizes) // 8))
        index.write(sizes)
        catalog.write(line)
        catalog.write(b",\n" if i + 1 < len(rows) else b"\n")
    catalog.write(b"]}\n")
    return catalog.getvalue(), index.getvalue()


def archive_bytes(catalog: bytes, index: bytes) -> bytes:
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as archive:
        for name, data in (("catalog.json", catalog), ("index.bin", index)):
            entry = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            entry.create_system = 3
            entry.external_attr = 0o100644 << 16
            archive.writestr(entry, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=9)
    return out.getvalue()


def build(stream, output: Path) -> dict:
    rows, license_bytes, counts, digest = read_source(stream)
    if digest != INPUT_DIGEST:
        raise ValueError(f"Source digest mismatch for {COMMIT}: {digest}")
    catalog, index = payloads(rows)
    bundle = archive_bytes(catalog, index)
    files = {"catalog.zip": bundle, "catalog.json": catalog, "index.bin": index, "LICENSE": license_bytes}
    manifest = {
        "version": VERSION, "repository": "https://github.com/TheDiscDb/data",
        "commit": COMMIT, "license": "MIT", "selected_source_sha256": digest,
        "counts": dict(sorted(counts.items())),
        "files": {name: {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
                  for name, data in files.items()},
    }
    output.mkdir(parents=True, exist_ok=True)
    (output / "LICENSE").write_bytes(license_bytes)
    (output / "catalog.zip").write_bytes(bundle)
    (output / "manifest.json").write_bytes((json.dumps(manifest, indent=2) + "\n").encode("utf-8"))
    return manifest


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, help="Local pinned codeload .tar or .tar.gz")
    parser.add_argument("--output", type=Path, default=OUTPUT, help="Directory for the generated assets")
    args = parser.parse_args()
    if args.archive and args.archive.suffix == ".tar":
        with args.archive.open("rb") as source:
            manifest = build(source, args.output)
    else:
        with (args.archive.open("rb") if args.archive else urllib.request.urlopen(URL, timeout=120)) as src:
            with gzip.GzipFile(fileobj=src, mode="rb") as source:
                manifest = build(source, args.output)
    print(json.dumps(manifest, indent=2))


if __name__ == "__main__":
    main()
