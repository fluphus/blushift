"""Offline checks for the generator and the exact assets read by the engine.

From the repository root, run
    python -B -m unittest discover -s tools/disc-catalog -v
"""

import hashlib
import io
import json
import struct
import tarfile
import unittest
import zipfile

import build_catalog as guide


def sample_tar(files):
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w") as tar:
        for path, data in files:
            info = tarfile.TarInfo(guide.ROOT + path)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    stream.seek(0)
    return stream


class GeneratorTests(unittest.TestCase):
    def test_sparse_chapters_and_placeholders(self):
        items = [
            {"Index": 4, "Title": "  Finale  /  Reprise "},
            {"Index": 1, "Title": "Overture"},
            {"Index": 3},
            {"Index": 5, "Title": "Chapter 5"},
        ]
        self.assertEqual(guide.chapters(items), ["Overture", "", "", "Finale / Reprise", ""])
        self.assertEqual(guide.chapters([{"Index": 1, "Title": "blank"}]), [])
        for invalid in (0, -1, 500000, True, "1"):
            with self.assertRaises(ValueError):
                guide.chapters([{"Index": invalid}])
        with self.assertRaises(ValueError):
            guide.chapters([{"Index": 1}, {"Index": 1}])

    def test_chapter_labels(self):
        for value in (
            None, 42, "", "  ", "00:41:15.003", "Time 3:32", "099", "---", "Chapter 002",
            "CHAPTER01", "Chapter IV", "Chapter 01 - 00:00:03", "Ｃｈａｐｔｅｒ ３",
            "Track #02", "Part Two", "Scene 79 81", "{empty chapter}", "unknown",
            "[Blank]", "Untitled", "第十二章", "チャプター 03", "S01E02", "00001.mpls(1)",
            "/mnt/video", r"C:\videos\clip", "D:/private/notes", r"\\server\share",
            "../title", "foo/../title", "BDMV/STREAM/12345.m2ts", "file:///tmp/notes.txt",
            "https://example.invalid/chapter", "<b>untrusted</b>", "bad\u202elabel",
            "invalid\nlabel", "A" * 300, "0123456789ABCDEF0123456789ABCDEF",
        ):
            with self.subTest(value=value):
                self.assertEqual(guide.chapter_label(value), "")
        for value in ("Prologue", "Opening / Credits", "Title Sequence", "Child",
                      "Chapter One: The Arrival", "千年の旅", "終章", "The Blank Page"):
            self.assertEqual(guide.chapter_label(value), value)

    def test_allowlist_and_uncertain_structural_fields(self):
        raw = {
            "Index": 1, "Name": "Disc 1", "Format": "Blu-Ray", "Fingerprint": "excluded",
            "ContentHash": "A" * 32, "GlobalDiscId": "B" * 40,
            "Titles": [
                {"SourceFile": "00008.mpls", "SegmentMap": "14,15,16", "Duration": "0:24:32",
                 "Size": 7_121_707_008, "Tracks": [{"Name": "excluded"}], "Comment": "excluded",
                 "Item": {"Title": "旅立ち", "Season": "1", "Episode": "17-22", "Type": "Episode",
                          "Description": "excluded", "Chapters": [{"Index": 2, "Title": "終章"}]}},
                {"SourceFile": "3", "SegmentMap": "1-3,4,...", "Duration": "0:00:00", "Size": 0},
                {"SourceFile": "._00008.m2ts"}, {"SourceFile": "../00008.mpls"},
            ],
        }
        disc = guide.disc_record(guide.DISC.fullmatch("data/series/作品 (2023)/part-2/disc01.json"), raw)
        self.assertEqual(disc, {
            "name": "作品 (2023)", "release": "part-2", "disc": "Disc 1", "format": "Blu-ray",
            "hash": "A" * 32, "id": "B" * 40,
            "titles": [
                {"source": "00008.mpls", "segments": "14,15,16", "duration": 1472,
                 "size": 7_121_707_008, "type": "Episode", "name": "旅立ち",
                 "season": "1", "episode": "17-22", "chapters": ["", "終章"]},
                {"source": "3"},
            ],
        })
        with self.assertRaises(ValueError):
            guide.seconds("0:74:00")

    def test_source_selection_order_and_integrity(self):
        disc = guide.compact({"Name": "Disc 1", "Format": "DVD", "Titles": []})
        selected = [
            ("LICENSE", b"test license"),
            ("data/series/Opera (2023)/part-2/disc01.json", disc),
            ("data/movie/印象 (2019)/uk/disc01.json", disc),
            ("data/sets/Set/boxset.json", b'{"Discs":[{"TitleSlug":"opera"}]}'),
        ]
        ignored = [
            ("data/series/Opera (2023)/part-2/disc01.odm.json", b"ignored"),
            ("data/series/Opera (2023)/part-2/disc01.ref", b"ignored"),
            ("data/movie/印象 (2019)/uk/front.jpg", b"ignored"),
            ("data/movie/印象 (2019)/tmdb.json", b"ignored"),
            ("data/movie/印象 (2019)/uk/disc01.txt", b"ignored"),
            ("../outside", b"ignored"),
        ]
        a = guide.read_source(sample_tar(selected + ignored))
        b = guide.read_source(sample_tar(reversed(selected)))
        self.assertEqual(a, b)
        self.assertEqual(a[2]["box_set_references"], 1)
        self.assertEqual(a[2]["discs"], 2)
        self.assertEqual(guide.payloads(a[0]), guide.payloads(b[0]))
        self.assertEqual(json.loads(guide.payloads(a[0])[0])["discs"][0]["name"], "印象 (2019)")
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            guide.build(sample_tar(selected), None)  # Must fail before creating any output.
        with self.assertRaisesRegex(ValueError, "Missing"):
            guide.read_source(sample_tar(selected[1:]))
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            guide.read_source(sample_tar(selected + selected[:1]))

    def test_binary_index_filters_and_deduplicates_sizes(self):
        titles = [
            {"size": 1, "duration": 3},
            {"source": "1", "size": 2},
            {"source": "2", "size": 0, "duration": 3},
            {"source": "3", "size": 9, "duration": 5},
            {"source": "4", "size": 1 << 35, "duration": 2},
            {"source": "5", "size": 9, "duration": 3},
        ]
        rows = {"a": guide.encode_disc({"name": "東京", "titles": titles}),
                "b": guide.encode_disc({"name": "Łódź", "titles": []})}
        catalog, index = guide.payloads(rows)
        self.assertEqual(struct.unpack_from("<8sI", index), (b"BSGUIDE1", 2))
        start, length, count = struct.unpack_from("<III", index, 12)
        self.assertEqual(count, 2)
        self.assertEqual(struct.unpack_from("<QQ", index, 24), (9, 1 << 35))
        self.assertEqual(struct.unpack_from("<III", index, 40), (start + length + 2, len(rows["b"][0]), 0))
        self.assertEqual(guide.archive_bytes(catalog, index), guide.archive_bytes(*guide.payloads(rows)))


class PackagedCatalogTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.manifest = json.loads((guide.OUTPUT / "manifest.json").read_bytes())
        cls.bundle = (guide.OUTPUT / "catalog.zip").read_bytes()
        with zipfile.ZipFile(io.BytesIO(cls.bundle)) as archive:
            cls.entries = archive.infolist()
            cls.catalog = archive.read("catalog.json")
            cls.index = archive.read("index.bin")

    def test_manifest_license_and_archive(self):
        self.assertEqual(self.manifest["commit"], guide.COMMIT)
        self.assertEqual(self.manifest["selected_source_sha256"], guide.INPUT_DIGEST)
        self.assertEqual([e.filename for e in self.entries], ["catalog.json", "index.bin"])
        for entry in self.entries:
            self.assertEqual(entry.date_time, (1980, 1, 1, 0, 0, 0))
            self.assertEqual(entry.compress_type, zipfile.ZIP_DEFLATED)
        license_bytes = (guide.OUTPUT / "LICENSE").read_bytes()
        self.assertEqual(hashlib.sha256(license_bytes).hexdigest(),
                         "76dbaec0e8c18a04b11aa11a42ffca54856fb0df7063ebcf5552c0ad1197504b")
        for filename, data in (("catalog.zip", self.bundle), ("catalog.json", self.catalog),
                               ("index.bin", self.index), ("LICENSE", license_bytes)):
            self.assertEqual(self.manifest["files"][filename],
                             {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()})

    def test_every_record_and_offset(self):
        catalog, index = io.BytesIO(self.catalog), io.BytesIO(self.index)
        self.assertEqual(catalog.readline(), b'{"version":1,"commit":"' + guide.COMMIT.encode() + b'","discs":[\n')
        magic, count = struct.unpack("<8sI", index.read(12))
        self.assertEqual((magic, count), (b"BSGUIDE1", 8259))
        totals = {"discs": count, "titles": 0, "indexed_sizes": 0, "named_chapters": 0,
                  "episode_titles": 0, "named_titles": 0, "titles_with_chapters": 0,
                  "empty_discs": 0, "Blu-ray_discs": 0, "UHD_discs": 0, "DVD_discs": 0}
        for i in range(count):
            offset, length, n = struct.unpack("<III", index.read(12))
            self.assertEqual(offset, catalog.tell())
            line = catalog.read(length)
            self.assertNotIn(b"\n", line)
            self.assertEqual(catalog.readline(), b",\n" if i + 1 < count else b"\n")
            disc = json.loads(line)
            self.assertEqual(guide.compact(disc), line)
            self.assertFalse(disc.keys() - {"name", "release", "disc", "format", "hash", "id", "titles"})
            for key in ("name", "release", "disc"):
                self.assertTrue(disc[key])
                self.assertEqual(guide.label(disc[key]), disc[key])
            self.assertIn(disc["format"], {"Blu-ray", "UHD", "DVD"})
            totals[disc["format"] + "_discs"] += 1
            titles = disc["titles"]
            totals["empty_discs"] += not titles
            sizes = sorted({t["size"] for t in titles if t.get("source") and
                            t.get("duration", 0) > 0 and t.get("size", 0) > 0})
            self.assertEqual(struct.unpack(f"<{n}Q", index.read(8 * n)), tuple(sizes))
            totals["indexed_sizes"] += n
            totals["titles"] += len(titles)
            for title in titles:
                self.assertFalse(title.keys() - {
                    "source", "segments", "duration", "size", "type", "name", "season", "episode", "chapters",
                })
                self.assertTrue(guide.SOURCE.fullmatch(title["source"]))
                for key in ("duration", "size"):
                    if key in title:
                        self.assertIs(type(title[key]), int)
                        self.assertGreater(title[key], 0)
                for key in ("season", "episode", "name", "segments", "type"):
                    if key in title:
                        self.assertIsInstance(title[key], str)
                totals["episode_titles"] += title.get("type") == "Episode"
                totals["named_titles"] += "name" in title
                totals["titles_with_chapters"] += "chapters" in title
                for name in title.get("chapters", []):
                    self.assertEqual(guide.chapter_label(name), name)
                    totals["named_chapters"] += bool(name)
        self.assertEqual(catalog.read(), b"]}\n")
        self.assertEqual(index.read(), b"")
        self.assertEqual(totals["titles"], 364909)
        for key, value in totals.items():
            self.assertEqual(self.manifest["counts"][key], value)

    def test_refresh_corrected_classifications(self):
        rows = {d.get("hash"): d for d in json.loads(self.catalog)["discs"]
                if d.get("hash") in {
                    "E8336804ED38A5D8B55DA40728804E9C",
                    "64BF465907B9A1C8DF015FC4A10B507B",
                    "A2329E7FEF0D0E7B4DBCCF68AD6A38E9",
                    "F497F3EC6CCB3A9502B00838307AED35",
                }}
        avatar = rows["E8336804ED38A5D8B55DA40728804E9C"]
        self.assertEqual(len(avatar["titles"]), 277)
        self.assertEqual([(t["source"], t["name"]) for t in avatar["titles"]
                          if t.get("type") == "MainMovie"], [
            ("00800.mpls", "Avatar: The Way of Water"),
            ("00801.mpls", "Avatar: The Way of Water (Spanish)"),
        ])
        free_guy = rows["64BF465907B9A1C8DF015FC4A10B507B"]
        self.assertEqual(len(free_guy["titles"]), 64)
        self.assertEqual([(t["source"], t["name"]) for t in free_guy["titles"]
                          if t.get("type") == "MainMovie"], [("00800.mpls", "Free Guy")])
        twin_peaks = rows["A2329E7FEF0D0E7B4DBCCF68AD6A38E9"]
        self.assertEqual(len(twin_peaks["titles"]), 50)
        self.assertEqual(sorted((t["type"], t["season"], t["episode"]) for t in twin_peaks["titles"]
                                if t.get("name") == "Log Lady Introduction"),
                         [("Extra", "00", str(i)) for i in range(45, 50)])
        pixar = rows["F497F3EC6CCB3A9502B00838307AED35"]
        self.assertEqual(len(pixar["titles"]), 57)
        self.assertEqual([(t["source"], t["type"], t["name"]) for t in pixar["titles"]
                          if t.get("name") in {"Beach Chair (Animation Test)", "Luxo Jr. (Pencil Test)"}], [
            ("00020.mpls", "Other", "Beach Chair (Animation Test)"),
            ("00021.mpls", "Other", "Beach Chair (Animation Test)"),
            ("00024.m2ts", "Other", "Luxo Jr. (Pencil Test)"),
        ])

    def test_requested_releases(self):
        releases = {}
        for line in io.BytesIO(self.catalog):
            if not line.startswith(b'{"name":'):
                continue
            if not any(key in line[:90] for key in (
                b"Frieren", b"Cowboy Bebop (1998)", b"Neon Genesis Evangelion",
                b"Hans Zimmer Live in Prague", b"District 9 (2009)",
            )):
                continue
            disc = json.loads(line.rstrip(b",\n"))
            if disc["format"] == "Blu-ray":
                releases.setdefault(disc["release"], []).append(disc)

        def find(disc, source):
            return next(t for t in disc["titles"] if t["source"] == source)

        frieren = releases["season-1-part-2-blu-ray-and-dvd"]
        self.assertEqual([find(d, "00008.mpls")["episode"] for d in frieren], ["17-22", "23-28"])
        first = find(frieren[0], "00009.mpls")
        self.assertEqual((first["season"], first["episode"], first["name"], first["duration"], first["size"]),
                         ("1", "17", "Take Care", 1472, 7_121_707_008))
        bebop = releases["2014-bluray-the-complete-series"]
        self.assertEqual(len(bebop), 4)
        first = find(bebop[0], "00009.mpls")
        self.assertEqual(first["name"], "Asteroid Blues")
        self.assertEqual(first["chapters"], ["Prologue", "Title Sequence", "Episode", "Commercial Break",
                                             "Ending Credits", "Next Episode"])
        eva = releases["2021-the-complete-series-blu-ray"]
        self.assertEqual(len(eva), 5)
        self.assertEqual([find(d, "00000.mpls")["episode"] for d in eva[:4]], ["1-7", "8-14", "15-20", "21-26"])
        concert = find(releases["2017-blu-ray"][0], "00000.mpls")
        self.assertEqual((concert["duration"], len(concert["chapters"])), (8311, 41))
        self.assertEqual(concert["chapters"][0], "Driving (Driving Miss Daisy)")
        self.assertEqual(concert["chapters"][-1], "Time (Inception)")
        movie = find(releases["2009-blu-ray-gb"][0], "00003.mpls")
        self.assertEqual((movie["type"], movie["name"], movie["segments"], movie["duration"], movie["size"]),
                         ("MainMovie", "District 9", "11", 6735, 24_495_630_336))


if __name__ == "__main__":
    unittest.main()
