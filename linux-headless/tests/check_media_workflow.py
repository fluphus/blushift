#!/usr/bin/env python3
"""Exercise the built Linux server with synthetic media and a private data directory."""

import gzip
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit
import wave
import zlib

import split_media


def tool(name):
    path = shutil.which(name)
    if not path:
        raise RuntimeError(f"Install MKVToolNix and flac to run this test ({name} missing)")
    return path


def cli(*args, payload=None, success=True):
    result = subprocess.run(
        [PROGRAM, *args, "--json"], text=True, input=json.dumps(payload) if payload else None,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60,
    )
    if (result.returncode == 0) != success:
        raise RuntimeError(f"{args[:2]} returned {result.returncode}: {result.stdout[:600]}")
    return json.loads(result.stdout)


def timecode(ns):
    return f"00:00:{ns // 1_000_000_000:02}.{ns % 1_000_000_000:09}"


def prepare_fixture(root, names, times):
    with wave.open("tone.wav", "wb") as audio:
        audio.setparams((2, 2, 48000, 0, "NONE", "not compressed"))
        audio.writeframes(b"\0" * 4 * 48000 * 6)

    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data)))

    Path("menu.png").write_bytes(
        b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 128, 64, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress((b"\0" + b"\x00\x2e\x45" * 128) * 64)) + chunk(b"IEND", b"")
    )
    chapters = "".join(
        f"<ChapterAtom><ChapterTimeStart>{timecode(t)}</ChapterTimeStart><ChapterDisplay>"
        f"<ChapterString>{name}</ChapterString><ChapterLanguage>eng</ChapterLanguage>"
        "</ChapterDisplay></ChapterAtom>" for t, name in zip(times, names)
    )
    Path("list.xml").write_text(
        '<?xml version="1.0" encoding="utf-8"?><Chapters><EditionEntry>' + chapters
        + "</EditionEntry></Chapters>", encoding="utf8",
    )
    movie = root / "Test 演唱会.mkv"
    subprocess.run([tool("mkvmerge"), "-q", "-o", movie, "--chapters", "list.xml", "tone.wav"],
                   check=True, timeout=30)
    return movie


def check_timeline(scan, names, times):
    assert scan["timestampSource"] == "mkv" and scan["embeddedNames"] == names
    assert [chapter["startNs"] for chapter in scan["chapters"]] == times


def chapter_edits(movie, names, times, data):
    for source in (movie.name, "file:" + movie.name, str(movie)):
        check_timeline(cli("chapter", "scan", "--source", source), names, times)
    assert not cli("chapter", "scan", "--source", movie, "--mpls", "00001", success=False)["ok"]
    review = cli("chapter", "review", "--source", movie, "--engine", "manual", "--image", "menu.png")
    assert [row["startNs"] for row in review["draft"]] == times
    assert review["timestampSource"] == "mkv" and review["embeddedNames"] == names
    assert review["requiresConfirmation"] and review["pageCount"] == 1
    assert [row["name"] for row in review["draft"]] == names
    assert all(row["source"] == "embedded" for row in review["draft"])
    assert cli("chapter", "review", "--source", movie)["draft"] == review["draft"]
    assert cli("history")["records"] == []
    info = movie.stat()
    history = data / "capture-history"
    history.mkdir(mode=0o700, parents=True, exist_ok=True)
    receipt = history / "capture-bd-42.json"
    receipt.write_text(json.dumps({
        "version": 1, "jobId": "bd-42", "mode": "mkv", "finishedAt": "2026-01-02T03:04:05Z",
        "origin": "manual", "outcome": "success", "name": "Demo", "destination": str(movie.parent),
        "files": [{"path": str(movie), "sizeBytes": info.st_size, "modifiedMs": info.st_mtime_ns // 1_000_000,
                   "titleId": 7, "metadata": {
                       "titleId": 7, "kind": "Episode", "name": "Compilation", "season": 1,
                       "episode": 17, "endEpisode": 18, "chapterNames": ["Do", "not", "overwrite"],
                   }}], "titleIds": [7], "layoutKey": "v1:" + "a" * 64,
    }))
    review_job = ["chapter", "review", "--job", "bd-42", "--file-index", "0"]
    match = ["episodes", "match", "--job", "bd-42", "--season", "1", "--show", "Series"]
    compilation = cli(*match)
    assert not compilation["complete"] and compilation["entries"] == []
    assert compilation["unmatched"] == [{"fileIndex": 0, "reason": "compilation"}]
    original = receipt.read_bytes()
    temporary = json.loads(original)
    item = temporary["files"][0]["metadata"]
    item.pop("endEpisode")
    item["name"] = "Opening"
    receipt.write_text(json.dumps(temporary))
    single = cli(*match)
    assert single["complete"] and single["entries"][0]["title"] == "Opening"
    assert single["entries"][0]["episode"] == 17 and single["entries"][0]["fileIndex"] == 0
    item["titleId"] = 9
    receipt.write_text(json.dumps(temporary))
    assert cli(*match)["unmatched"] == [{"fileIndex": 0, "reason": "unbound"}]
    receipt.write_bytes(original)
    restored = cli(*review_job, "--split-dir", movie.parent / "preview", "--cut", "3")
    assert restored["draft"] == review["draft"]
    assert restored["split"]["episodeRange"]["episode"] == 17
    assert restored["split"]["suggestedCuts"] is None  # 3 marks cannot divide evenly into 2
    split = restored["split"]["plan"]
    assert split["sourceMkv"] == str(movie) and not split["overwrite"]
    assert split["trueHdPreroll"] is True
    assert split["segments"][0]["ranges"] == [{"startNs": 0, "endNs": times[2]}]
    assert split["segments"][1]["ranges"] == [{"startNs": times[2], "endNs": None}]
    cli("split", "--plan", "-", "--dry-run", payload=split)
    assert not (movie.parent / "preview").exists()
    assert not cli(*review_job, "--cut", "3", success=False)["ok"]
    assert not cli(*review_job, "--source", movie, success=False)["ok"]
    query = {"kind": "mkv", "layoutKey": "v1:" + "a" * 64, "titleIds": [7]}
    assert cli("history", "check", "--query", "-", payload=query)["result"]["record"]["jobId"] == "bd-42"
    previous = movie.stat()
    os.utime(movie, ns=(previous.st_atime_ns, previous.st_mtime_ns + 2_000_000_000))
    assert not cli(*review_job, success=False)["ok"]
    assert cli("history", "check", "--job", "bd-42")["result"]["available"] == [False]
    os.utime(movie, ns=(previous.st_atime_ns, previous.st_mtime_ns))
    print("PASS  Receipt-bound chapter review, real cut points, no writes and changed-file rejection")
    names[1] = "Act II — 幕間"
    edits = {"chapters": [dict(startNs=t, name=name) for t, name in zip(times, names)]}
    args = ["chapter", "apply", "--mkv", movie, "--chapters", "-", "--mkvpropedit", tool("mkvpropedit")]
    before = hashlib.sha256(movie.read_bytes()).digest(), receipt.read_bytes()
    cli(*args, "--dry-run", payload=edits)
    assert before == (hashlib.sha256(movie.read_bytes()).digest(), receipt.read_bytes())
    cli(*args, payload=edits)
    check_timeline(cli("chapter", "scan", "--source", movie), names, times)
    raw = subprocess.check_output([tool("mkvextract"), movie, "chapters"], timeout=20,
                                  env={**os.environ, "LC_ALL": "C.UTF-8"}).decode()
    assert all(timecode(t) in raw for t in times) and all(name in raw for name in names)
    record = cli("history")["records"][0]
    assert record["files"][0]["modifiedMs"] == movie.stat().st_mtime_ns // 1_000_000
    assert record["files"][0]["sizeBytes"] == movie.stat().st_size
    assert len(record["files"]) == 1 and record["files"][0]["titleId"] == 7
    print("PASS  MKV scan, image review, dry run, CLI chapter write, receipt and independent readback")


def request(port, path, token=None, payload=None):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=25)
    headers = {"Authorization": "Bearer " + token} if token else {}
    if payload is not None:
        headers.update({"Content-Type": "application/json", "X-Blushift-Confirm": "true"})
    try:
        connection.request("POST" if payload else "GET", path,
                           json.dumps(payload) if payload else None, headers)
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


def check_static_files(port, html):
    paths = set(re.findall(rb'(?:href|src)="(/assets/[\w./-]+\.(?:js|mjs|css))"', html))
    assert any(p.endswith((b".js", b".mjs")) for p in paths)
    assert any(p.endswith(b".css") for p in paths)
    total = transferred = 0
    for path in sorted(p.decode("ascii") for p in paths):
        status, plain = request(port, path)
        assert status == 200 and plain
        original = Path(__file__).resolve().parents[2] / "app" / "dist" / path.lstrip("/")
        assert original.read_bytes() == plain
        total += len(plain)
        for encoding in ("br, gzip", "gzip;q=0, *"):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
            try:
                conn.request("GET", path, headers={"Accept-Encoding": encoding})
                response = conn.getresponse()
                body = response.read()
                assert response.status == 200 and len(body) == int(response.getheader("Content-Length"))
                assert response.getheader("Vary") == "Accept-Encoding"
                if encoding == "br, gzip" and len(plain) >= 4096:
                    assert response.getheader("Content-Encoding") == "gzip"
                    assert gzip.decompress(body) == plain and len(body) < len(plain)
                else:
                    assert response.getheader("Content-Encoding") is None and body == plain
                if encoding == "br, gzip":
                    transferred += len(body)
            finally:
                conn.close()
    print(f"PASS  WebUI scripts and styles match the production build ({total:,} -> {transferred:,} bytes)")


def automation(port, token, ipc):
    def live(*args, **kwargs):
        result = cli("automation", *args, "--port", str(port), **kwargs)
        assert token not in json.dumps(result) and "synthetic-private" not in json.dumps(result)
        return result

    before = live("status")
    assert before["triggerState"] == "disabled" and before["reviews"] == []
    initial = live("settings")
    assert initial["settingsRevision"] == before["settingsRevision"]
    assert "webhookUrl" not in initial["settings"]
    policy = ("policy", "--key", "slot:sr10", "--mode", "review")
    preview = live(*policy, "--dry-run")
    assert preview["settings"]["drivePolicies"]["slot:sr10"] == "review"
    assert live("settings") == initial
    saved = live(*policy, "--revision", initial["settingsRevision"])
    assert saved["changed"] and not saved["settings"]["enabled"]
    assert ipc("headless_status")["settings"]["drivePolicies"]["slot:sr10"] == "review"
    stale = live("configure", "--patch", "-", "--revision", initial["settingsRevision"],
                 payload={"maxConcurrent": 3}, success=False)
    assert stale["error"]["code"] == "HEADLESS_SETTINGS_CONFLICT"
    patch = {"maxConcurrent": 2, "mkvScope": "smart", "webhookUrl": "https://example.invalid/synthetic-private"}
    adjust = ("configure", "--patch", "-")
    assert live(*adjust, "--dry-run", payload=patch)["settings"]["webhookConfigured"]
    assert live("settings")["settings"] == saved["settings"]
    new = live(*adjust, payload=patch)
    assert new["settings"]["drivePolicies"] == {"slot:sr10": "review"}
    assert new["settings"]["maxConcurrent"] == 2 and new["settings"]["mkvScope"] == "smart"
    assert not live(*adjust, payload={"maxConcurrent": 99}, success=False)["ok"]
    assert not live(*adjust, payload={"unknown": True}, success=False)["ok"]
    assert live("policy", "--key", "slot:sr10", "--mode", "inherit")["settings"]["drivePolicies"] == {}
    assert ipc("headless_settings_get")["settings"]["webhookUrl"] == patch["webhookUrl"]
    for choice in [["--skip"], ["--title", "0", "--title", "2"]]:
        failed = live("resolve", "--review", "a" * 32, *choice, success=False)
        assert failed["error"]["code"] == "HEADLESS_REVIEW_STALE"
    stopped = live("cancel", "--drive", "/dev/sr10", success=False)
    assert stopped["error"]["code"] == "HEADLESS_NO_ACTIVE_JOB"
    assert not live("status")["active"]
    restore = {"maxConcurrent": initial["settings"]["maxConcurrent"],
               "mkvScope": initial["settings"]["mkvScope"], "webhookUrl": ""}
    assert live(*adjust, payload=restore)["settings"] == initial["settings"]


def server(root, data, check):
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    settings = data / "webui-settings.json"
    args = [PROGRAM, "serve", "--bind", "local", "--no-daemon", "--port", str(port), "--json"]
    process = subprocess.Popen(args, cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline and process.poll() is None:
            if settings.exists():
                try:
                    if request(port, "/api/v1/health")[0] == 401:
                        break
                except OSError:
                    pass
            time.sleep(0.05)
        else:
            raise RuntimeError("Loopback WebUI did not start")
        token = json.loads(settings.read_text())["token"]
        assert len(token) == 32
        status, body = request(port, "/api/v1/health", token)
        assert status == 200 and json.loads(body)["mode"] == "webui"
        status, body = request(port, "/")
        assert status == 200 and b"/__webui/bridge.js" in body
        check_static_files(port, body)
        status, body = request(port, "/__webui/bridge.js")
        assert status == 200 and b"/api/v1/health" in body and b"webui-settings.json" in body

        def ipc(cmd, ok=True, **args):
            status, response = request(port, "/api/v1/ipc", token, {"cmd": cmd, "args": args})
            result = json.loads(response)
            if result["ok"] != ok or (ok and status != 200):
                detail = str(result.get("error", {})).replace(token, "[hidden]")
                raise RuntimeError(f"{cmd} returned {status}, {detail[:1250]}")
            return result.get("data" if ok else "error")

        # --no-daemon accepts preferences, but cannot promise an automatic job.
        for command in ("headless_status", "headless_settings_get"):
            state = ipc(command)
            assert state["triggerState"] == "disabled" and "triggerState" not in state["settings"]
        automation(port, token, ipc)
        check(ipc)
    finally:
        if process.poll() is None:
            process.terminate()
        try:
            stdout, stderr = process.communicate(timeout=25)
        except subprocess.TimeoutExpired:
            process.kill()
            process.communicate()
            raise
    assert process.returncode == 0
    summary = json.loads(stdout)
    assert summary["ok"] and summary["interrupted"]
    report = summary["webui"]
    assert report["port"] == port and report["tokenHint"] is None
    assert Path(report["tokenPath"]) == settings
    assert f"127.0.0.1:{port}".encode() in stderr and str(settings).encode() in stderr
    assert token.encode() not in stdout + stderr
    assert (token[:4] + "…").encode() not in stdout + stderr
    assert ("…" + token[-4:]).encode() not in stdout + stderr
    return token


def check_flac_split(work, ipc):
    pcm = split_media.make_sources(work)
    before = cli("history")["records"]
    for client, name, flac_count, sub_count in [
        ("cli", "audio", 2, 0),
        ("cli", "movie", 2, 3),
        ("http", "movie", 2, 3),
        ("http", "plain", 0, 3),
        ("cli", "high", 1, 1),
        ("cli", "sync", 2, 3),
        ("http", "sync", 2, 3),
    ]:
        # The 1.990 s cut is between video keyframes. The fractional chapter
        # in the sync case represents the same MKV tick as the 2 s keyframe.
        cut = 2_000_333_333 if name == "sync" else 1_990_000_000
        source = work / f"{name}.mkv"
        target = work / f"{client}-{name}"
        original = hashlib.sha256(source.read_bytes()).digest(), source.stat().st_mtime_ns
        plan = {
            "sourceMkv": str(source), "outputDir": str(target), "totalDurationNs": 4_000_000_000,
            "segments": [
                {"fileName": "A.mkv", "ranges": [{"startNs": 0, "endNs": cut}]},
                {"fileName": "B.mkv", "ranges": [{"startNs": cut, "endNs": None}]},
            ],
        }
        if name == "high":
            for scan in (cli("chapter", "scan", "--source", source), ipc("chapter_scan", source=str(source))):
                assert scan["flacTrackIds"] == [1] and scan["subtitleTrackIds"] == [2], scan
        if name == "sync":
            # Explicit JSON opt-out must survive IPC and CLI deserialization.
            # check_parts reassembles the extracted packets byte for byte.
            plan["trueHdPreroll"] = False
        if client == "cli" and name == "movie":
            dry = cli("split", "--plan", "-", "--dry-run", payload=plan)
            assert dry["strategy"] == "inspectTimeline" and dry["argv"] is dry["commandline"] is None
            assert dry["requiredTools"] == ["mkvmerge", "mkvextract", "flac"] and not dry["missingTools"]
            assert dry["flacTrackIds"] == [1, 2] and dry["subtitleTrackIds"] == [3, 4, 5]
            incomplete = work / "mkvmerge"
            incomplete.write_text("#!/bin/sh\nexit 77\n", encoding="ascii")
            incomplete.chmod(0o700)
            for flag, path, code in [("--mkvmerge", incomplete, "MKVEXTRACT_NOT_FOUND"),
                                     ("--flac", work / "absent", "FLAC_NOT_FOUND")]:
                error = cli("split", "--plan", "-", flag, str(path), payload=plan, success=False)
                assert error["error"]["code"] == code, error
            assert not target.exists() and cli("history")["records"] == before
        if client == "cli":
            result = cli("split", "--plan", "-", payload=plan)
            assert result["executed"] and result["status"] == "success"
        else:
            result = ipc("chapter_mkv_split", request=plan)
        counts = result["flacTrackCount"], result["subtitleTrackCount"]
        assert all(type(n) is int for n in counts) and counts == (flac_count, sub_count), result
        outputs = result["outputs"]
        assert "vlcPlaylistPath" not in result
        assert all("trueHdLeadNs" not in item and "vlcStartNs" not in item for item in outputs)
        paths = [target / "A.mkv", target / "B.mkv"]
        assert [Path(item["path"]) for item in outputs] == paths and set(target.iterdir()) == set(paths)
        assert [(item["startNs"], item["endNs"]) for item in outputs] == [(0, cut), (cut, None)]
        assert all(path.stat().st_size == item["sizeBytes"] > 0 for path, item in zip(paths, outputs))
        if name == "high":
            split_media.check_high_resolution(source, paths, pcm)
        else:
            split_media.check_parts(source, paths, pcm, 1990 if name == "audio" else 2000)

        job = result["jobId"]
        check = cli("history", "check", "--job", job)["result"]
        assert check["available"] == [True, True] and check["record"]["jobId"] == job
        assert check["record"]["origin"] == "split"
        assert [Path(item["path"]) for item in check["record"]["files"]] == paths
        ipc("capture_history_forget", jobId=job)
        assert cli("history")["records"] == before and all(path.is_file() for path in paths)
        assert (hashlib.sha256(source.read_bytes()).digest(), source.stat().st_mtime_ns) == original
        print(f"PASS  {client} {name} split, {flac_count} FLAC and {sub_count} subtitle tracks, media and receipt")

    for client, name, lead in [("cli", "sync", 5), ("http", "dual", 8)]:
        source = work / f"{name}.mkv"
        original = hashlib.sha256(source.read_bytes()).digest(), source.stat().st_mtime_ns
        target = work / f"{client}-preroll"
        scan = ipc("chapter_scan", source=str(source), forSplit=True)
        assert scan["chapters"] == scan["embeddedNames"] == []
        assert scan["trueHdTrackIds"] == ([3] if name == "sync" else [3, 4])
        assert scan["totalDurationNs"] == 4_000_000_000
        direct = cli("chapter", "scan", "--source", source, "--for-split")
        assert all(direct[key] == value for key, value in scan.items()), direct
        assert cli("chapter", "scan", "--source", source, success=False)["error"]["code"] == "CHAPTERS_EMPTY"
        assert ipc("chapter_scan", source=str(source), ok=False)["code"].lower() == "chapters_empty"
        cut = 2_000_333_333
        if client == "cli":
            args = ["split", "--mkv", source, "--output-dir", target, "--cut", timecode(cut)]
            preview = cli(*args, "--dry-run")
            assert preview["trueHdPreroll"] and preview["trueHdTrackIds"] == [3]
            assert not target.exists() and cli("history")["records"] == before
            result = cli(*args)
            assert [item["fileName"] for item in result["outputs"]] == ["part-001.mkv", "part-002.mkv"]
        else:
            plan = {"sourceMkv": str(source), "outputDir": str(target),
                    "segments": [{"fileName": "A.mkv", "ranges": [{"startNs": 0, "endNs": cut}]},
                                 {"fileName": "B.mkv", "ranges": [{"startNs": cut, "endNs": None}]}]}
            result = ipc("chapter_mkv_split", request=plan)
        assert [item["startNs"] for item in result["outputs"]] == [0, cut]
        assert [item["trueHdLeadNs"] for item in result["outputs"]] == [0, lead * 1_000_000]
        paths = [Path(item["path"]) for item in result["outputs"]]
        playlist = Path(result["vlcPlaylistPath"])
        assert set(target.iterdir()) == {*paths, playlist}
        assert "vlcStartNs" not in result["outputs"][0]
        assert result["outputs"][1]["vlcStartNs"] == lead * 1_000_000 - 500_000
        start = f"#EXTVLCOPT:start-time=0.{lead - 1:03}500"
        assert playlist.read_text(encoding="utf8").splitlines() == [
            "#EXTM3U", f"#EXTINF:-1,{paths[0].name}", f"./{paths[0].name}",
            f"#EXTINF:-1,{paths[1].name}", start, f"./{paths[1].name}",
        ]
        # The playlist must never become an episode or a history output.
        files = cli("history", "check", "--job", result["jobId"])["result"]["record"]["files"]
        assert [Path(item["path"]) for item in files] == paths
        if client == "http":
            # Handoff must still work after the sidecar goes away. No
            # unauthenticated location or private path is copied into it.
            playlist.unlink()
            for idx, path in enumerate(paths):
                ticket = ipc("webui_media_handoff", path=str(path))
                url = urlsplit(ticket["playlistUrl"])
                assert url.hostname == "127.0.0.1" and url.path == "/api/v1/media/playlist.m3u"
                status, body = request(url.port, f"{url.path}?{url.query}")
                assert status == 200 and str(target).encode() not in body
                lines = body.decode("utf-8-sig").splitlines()
                assert [line for line in lines if "start-time=" in line] == ([start] if idx else [])
        split_media.check_preroll(source, paths, pcm, lead)
        assert (hashlib.sha256(source.read_bytes()).digest(), source.stat().st_mtime_ns) == original
        ipc("capture_history_forget", jobId=result["jobId"])
        assert cli("history")["records"] == before
        if client == "cli":
            direct = cli("split", "--mkv", source, "--output-dir", work / "direct-off",
                         "--cut", timecode(cut), "--no-truehd-preroll")
            assert "vlcPlaylistPath" not in direct
            assert all("trueHdLeadNs" not in item and "vlcStartNs" not in item for item in direct["outputs"])
            split_media.check_parts(source, [Path(item["path"]) for item in direct["outputs"]], pcm, 2000)
            ipc("capture_history_forget", jobId=direct["jobId"])
            assert cli("history")["records"] == before
        print(f"PASS  {client} unchaptered MKV, manual cuts, default {name} TrueHD pre-roll, FLAC, SRT and PGS")

    source = work / "movie.mkv"
    target = work / "joined"
    ranges = [{"startNs": 0, "endNs": 1_600_000_000}, {"startNs": 2_400_000_000, "endNs": None}]
    result = ipc("chapter_mkv_split", request={
        "sourceMkv": str(source), "outputDir": str(target),
        "segments": [{"fileName": "joined.mkv", "ranges": ranges}],
    })
    assert result["flacTrackCount"] == 2 and result["subtitleTrackCount"] == 3
    split_media.check_joined(source, target / "joined.mkv", pcm)
    ipc("capture_history_forget", jobId=result["jobId"])
    assert cli("history")["records"] == before
    print("PASS  HTTP joined ranges, aligned frames, PCM, single subtitle events and empty PGS track")

    source = split_media.make_boundary_source(work)
    cuts = [0, 990_000_000, 1_990_000_000, 2_990_000_000, None]
    result = ipc("chapter_mkv_split", request={
        "sourceMkv": str(source), "outputDir": str(work / "boundaries"),
        "segments": [{"fileName": f"E{i}.mkv", "ranges": [{"startNs": a, "endNs": b}]}
                     for i, (a, b) in enumerate(zip(cuts, cuts[1:]))],
    })
    split_media.check_text_boundaries(source, [Path(file["path"]) for file in result["outputs"]])
    ipc("capture_history_forget", jobId=result["jobId"])
    assert cli("history")["records"] == before
    print("PASS  Overlapping SSA across four episodes and SRT exactly at each boundary")
    check_protected_publication(work, before, ipc)
    check_failed_publication(work, before)


def check_protected_publication(work, before, ipc):
    """Validate the final remux, including a failure after the first file is ready."""
    source = work / "concert.mkv"
    # A chapter timestamp 1/3 ms past its video tick used to leave a tiny
    # duplicate of the previous chapter in the second file.
    marks = work / "fractional.txt"
    marks.write_text((work / "markers.txt").read_text().replace("02.000", "02.000333333"))
    split_media.run("mkvmerge", "-q", "--chapters", marks, "-o", source,
                    work / "video.ivf", "--sync", "0:1995", work / "silence.thd", work / "text.srt")
    original = source.read_bytes()
    signature = bytes.fromhex("f8726fba")
    assert original.count(signature) == 2
    check_timeline(cli("chapter", "scan", "--source", source), ["First", "Second"], [0, 2_000_333_333])
    base = ["split", "--mkv", source, "--cut", "2.000333333", "--truehd-preroll", "--output-dir"]
    result = cli(*base, work / "concert")
    second = Path(result["outputs"][1]["path"])
    lead = result["outputs"][1]["trueHdLeadNs"]
    assert lead == 5_000_000
    check_timeline(cli("chapter", "scan", "--source", result["outputs"][0]["path"]), ["First"], [0])
    check_timeline(cli("chapter", "scan", "--source", second), ["Second"], [lead])
    chapter_text = split_media.run("mkvextract", "-q", second, "chapters", "--simple", "-")
    assert b"Second" in chapter_text and b"First" not in chapter_text
    ipc("capture_history_forget", jobId=result["jobId"])
    # An excerpt has no adjacent output whose chapter UID can be compared.
    # Use the indexed video boundary and retain the real chapter at the lead.
    excerpt = {"sourceMkv": str(source), "outputDir": str(work / "single-chapter"),
               "segments": [{"fileName": "Song.mkv", "ranges": [{"startNs": 2_000_333_333}]}]}
    result = ipc("chapter_mkv_split", request=excerpt)
    item, = result["outputs"]
    assert item["trueHdLeadNs"] == lead
    check_timeline(cli("chapter", "scan", "--source", item["path"]), ["Second"], [lead])
    ipc("capture_history_forget", jobId=result["jobId"])
    assert cli("history")["records"] == before and source.read_bytes() == original
    wrapper = work / "test-preroll-mkvmerge"
    for mode in ("prefix", "body", "subtitle", "padding", "sign", "timestamp"):
        target = work / f"changed-{mode}"
        wrapper.write_text(f"""#!/usr/bin/env python3
from pathlib import Path
import subprocess, sys
args = sys.argv[1:]
status = subprocess.call([{tool("mkvmerge")!r}, *args])
if status in (0, 1) and "--append-to" in args:
    output = Path(args[args.index("-o") + 1])
    data = bytearray(output.read_bytes())
    signature = {signature!r}
    assert data.count(signature) == 2
    mask = 1
    if {mode!r} == "subtitle":
        offset = data.index({"跨集字幕".encode()!r})
    elif {mode!r} in ("padding", "sign", "timestamp"):
        # 833334 ns is one whole AU, rounded up so that even players
        # truncating to an integer sample count suppress all 40 samples.
        marker = bytes.fromhex("75a283") + (833334).to_bytes(3, "big")
        if {mode!r} == "timestamp":
            # Move just the final masked AU ahead one tick. Its bytes and
            # padding are still correct but VLC could expose that packet.
            block = data.rindex(b"\\x82\\x00\\x04\\x00", 0, data.rindex(marker))
            offset = block + 2
        else:
            offset = data.index(marker) + (3 if {mode!r} == "sign" else 5)
            if {mode!r} == "sign":
                mask = 0x80
    else:
        offset = (data.index(signature) if {mode!r} == "prefix" else data.rindex(signature)) + 12
    data[offset] ^= mask
    output.write_bytes(data)
sys.exit(status)
""", encoding="utf8")
        wrapper.chmod(0o700)
        error = cli(*base, target, "--mkvmerge", wrapper, success=False)
        assert error["error"]["code"] == "MKV_SPLIT_VERIFY_FAILED", error
        assert not list(target.iterdir()) and cli("history")["records"] == before
        assert source.read_bytes() == original

    # A malformed rate code must fail the entire batch. For the missing-sync
    # test request the second interval alone, because some mkvmerge builds
    # omit an audio track with no recognizable sync when reopening part one.
    bad_rate = work / "bad-rate.mkv"
    broken = bytearray(original)
    broken[broken.index(signature) + len(signature)] = 0xf0
    bad_rate.write_bytes(broken)
    target = work / "invalid-rate"
    error = cli("split", "--mkv", bad_rate, "--output-dir", target, "--cut", "2", success=False)
    assert error["error"]["code"] == "MKV_SPLIT_TRUEHD_FAILED", error
    assert "--no-truehd-preroll" in error["error"]["hint"], error
    assert not list(target.iterdir()) and cli("history")["records"] == before
    no_sync = work / "missing-sync.mkv"
    no_sync.write_bytes(original.replace(signature, bytes(4), 1))
    target = work / "no-sync"
    plan = {"sourceMkv": str(no_sync), "outputDir": str(target), "trueHdPreroll": True,
            "segments": [{"fileName": "B.mkv", "ranges": [{"startNs": 2_000_000_000}]}]}
    error = cli("split", "--plan", "-", payload=plan, success=False)
    assert error["error"]["code"] == "MKV_SPLIT_TRUEHD_FAILED", error
    assert not list(target.iterdir()) and cli("history")["records"] == before
    print("PASS  Preserved chapter clock, rejected damaged TrueHD data, discard markers, subtitles and missing sync")


def check_failed_publication(work, before):
    """A late failure on the second output must not publish the first one."""
    source = work / "plain.mkv"
    original = hashlib.sha256(source.read_bytes()).digest()
    wrapper = work / "test-mkvmerge"
    for mode, code in [("subtitle", "MKV_SPLIT_VERIFY_FAILED"), ("conflict", "MKV_SPLIT_EXISTS")]:
        target = work / mode
        plan = {
            "sourceMkv": str(source), "outputDir": str(target),
            "segments": [{"fileName": "A.mkv", "ranges": [{"startNs": 0, "endNs": 2_000_000_000}]},
                         {"fileName": "B.mkv", "ranges": [{"startNs": 2_000_000_000, "endNs": None}]}],
        }
        # Use the real tool, then change a single character in the second
        # episode or simulate another application creating B.mkv during export.
        wrapper.write_text(f"""#!/usr/bin/env python3
from pathlib import Path
import subprocess, sys
args = sys.argv[1:]
status = subprocess.call([{tool("mkvmerge")!r}, *args])
if status in (0, 1) and "--split" not in args:
    output = Path(args[args.index("-o") + 1])
    data = output.read_bytes()
    if b"Second" in data:
        if {mode!r} == "subtitle":
            assert data.count(b"Second") == 1
            output.write_bytes(data.replace(b"Second", b"SeconX"))
        else:
            with Path({str(target / "B.mkv")!r}).open("xb") as other:
                other.write(b"existing")
sys.exit(status)
""", encoding="utf8")
        wrapper.chmod(0o700)
        error = cli("split", "--plan", "-", "--mkvmerge", wrapper, payload=plan, success=False)
        assert error["error"]["code"] == code, error
        expected = {"B.mkv": b"existing"} if mode == "conflict" else {}
        assert {file.name: file.read_bytes() for file in target.iterdir()} == expected
        assert cli("history")["records"] == before and hashlib.sha256(source.read_bytes()).digest() == original
    print("PASS  Changed subtitle and late target conflict rejected before publication")


def file_source_capture(root, movie, names):
    # Run the real CLI process and robot parser without optical hardware.
    # Only the external command is simulated. The saved MKV is our own fixture.
    directory = root / "演出 1"
    (directory / "BDMV").mkdir(parents=True)
    (directory / "BDMV" / "index.bdmv").write_bytes(b"INDX0200")
    tool_path = root / "makemkvcon"
    shutil.copyfile(movie, root / "input.mkv")
    tool_path.write_text("""#!/usr/bin/env python3
import shutil
import sys
from pathlib import Path

root = Path(__file__).parent
if "info" in sys.argv:
    print('''TCOUNT:1
CINFO:1,6209,"Blu-ray disc"
TINFO:0,8,0,"41"
TINFO:0,9,0,"2:18:31"
TINFO:0,11,0,"42959732736"
TINFO:0,16,0,"00000.mpls"
TINFO:0,26,0,"0"
TINFO:0,27,0,"concert_t00.mkv"''')
elif "mkv" in sys.argv and sys.argv[-2] == "0":
    target = Path(sys.argv[-1])
    if target.parent != root or target.name != "saved":
        raise SystemExit(1)
    shutil.copyfile(root / "input.mkv", target / "concert_t00.mkv")
    print('MSG:5005,0,1,"1 titles saved","%1 titles saved","1"')
else:
    raise SystemExit(1)
""", encoding="utf8")
    tool_path.chmod(0o700)
    os.environ["BLUSHIFT_MAKEMKV_EXE"] = str(tool_path)
    os.environ["BLUSHIFT_MAKEMKV_PATH"] = str(tool_path)
    source = ["--source", "file:" + str(directory)]
    report = cli("disc", "titles", *source)
    guide = report["guide"]
    assert report["drive"] is None and report["source"] == source[1]
    assert guide["recommendedIds"] == [0] and not guide["needsReview"]
    assert len(guide["matches"][0]["chapterNames"]) == 41
    key = guide["layoutKey"]
    assert key.startswith("v1:")
    rip = ["disc", "rip", *source, "--title", "smart", "--expect-layout"]
    stale = cli(*rip, "v1:" + "0" * 64, "--output", root / "stale", success=False)
    assert stale["error"]["code"] == "DISC_LAYOUT_CHANGED" and not (root / "stale").exists()
    result = cli(*rip, key, "--output", root / "saved")["result"]
    assert result["status"] == "success" and result["titles_completed"] == 1
    job = result["job_id"]
    query = {"kind": "mkv", "layoutKey": key, "titleIds": [0]}
    saved = cli("history", "check", "--query", "-", payload=query)["result"]
    assert saved["available"] == [True] and saved["record"]["jobId"] == job
    assert saved["record"]["files"][0]["metadata"] == guide["matches"][0]
    duplicate = cli(*rip, key, "--output", root / "duplicate", success=False)
    assert duplicate["error"]["code"] == "DISC_ALREADY_SAVED"
    assert duplicate["result"]["duplicateJobId"] == job and not (root / "duplicate").exists()
    review = cli("chapter", "review", "--job", job, "--file-index", "0")
    assert [r["name"] for r in review["draft"]] == names
    assert review["warnings"] and not review["split"]["suggestedCuts"]
    print("PASS  Simulated disc folder, offline catalog, stale layout, smart capture, duplicate and chapter mismatch")


def workflow(root):
    data = root / "data" / "Blushift"
    names = ["序曲", "Act 2", "アンコール"]
    times = [123, 1_250_000_987, 3_800_000_000]
    movie = prepare_fixture(root, names, times)
    # Headless installations can start with an ASCII locale. Only the children
    # of the product get this setting. The fixture creation above uses UTF-8.
    os.environ.update(LC_ALL="C", LANG="C")
    chapter_edits(movie, names, times, data)
    out = root / "已拆分 ライブ"
    plan = {
        "sourceMkv": str(movie), "outputDir": str(out), "totalDurationNs": 6_000_000_000,
        "segments": [
            {"fileName": "A.mkv", "ranges": [{"startNs": 0, "endNs": 3_800_000_000}]},
            {"fileName": "B.mkv", "ranges": [{"startNs": 3_800_000_000, "endNs": None}]},
        ],
    }
    cli("split", "--plan", "-", "--dry-run", payload=plan)
    assert not out.exists() and len(cli("history")["records"]) == 1

    def first_session(ipc):
        with tempfile.TemporaryDirectory(prefix="分集 ", dir=root) as work:
            check_flac_split(Path(work), ipc)
        names[2] = "Encore"
        chapters = [dict(startNs=t, name=name) for t, name in zip(times, names)]
        ipc("chapter_apply", mkvPath=str(movie), chapters=chapters)
        check_timeline(ipc("chapter_scan", source=str(movie)), names, times)
        check = ipc("capture_history_check", query={"kind": "job", "jobId": "bd-42"})
        assert check["available"] == [True]
        result = ipc("chapter_mkv_split", request=plan)
        assert result["flacTrackCount"] == result["subtitleTrackCount"] == 0
        outputs = result["outputs"]
        assert [Path(output["path"]) for output in outputs] == [out / "A.mkv", out / "B.mkv"]
        assert all(Path(output["path"]).stat().st_size == output["sizeBytes"] > 0 for output in outputs)
        assert not movie.with_suffix(".nfo").exists()
        print("PASS  WebUI chapter edit, independent scan, lossless split and final output paths")

    first_token = server(root, data, first_session)
    records = cli("history")["records"]
    assert len(records) == 2
    receipt = next(row for row in records if row["origin"] == "split")
    job = receipt["jobId"]
    assert receipt["layoutKey"] is None
    assert [Path(item["path"]) for item in receipt["files"]] == [out / "A.mkv", out / "B.mkv"]

    def second_session(ipc):
        check = ipc("capture_history_check", query={"kind": "job", "jobId": job})
        assert check["available"] == [True, True]
        first = {"fileIndex": 0, "showTitle": "Series", "episode": 17, "season": 1, "title": "A & B"}
        second = {**first, "fileIndex": 1, "episode": 18, "title": "Encore"}
        ipc("capture_history_write_nfos", False, jobId=job, entries=[dict(first, path=str(movie))])
        ipc("capture_history_write_nfos", jobId=job, entries=[second, first])
        assert "<episode>18</episode>" in (out / "B.nfo").read_text()
        assert "<title>A &amp; B</title>" in (out / "A.nfo").read_text()
        assert not movie.with_suffix(".nfo").exists()
        ipc("capture_history_write_nfos", False, jobId=job, entries=[first])
        ipc("capture_history_forget", jobId=job)
        assert (out / "A.mkv").is_file() and (out / "B.nfo").is_file()
        assert ipc("capture_history_check", query={"kind": "job", "jobId": job}) is None

    assert server(root, data, second_session) == first_token
    assert len(cli("history")["records"]) == 1
    print("PASS  Restart, private token, reported port, NFO binding, no overwrite and forget")
    print("PASS  Authenticated CLI and WebUI share live settings, policy, revision and review validation")
    plan["outputDir"] = str(root / "cli-split")
    actual = cli("split", "--plan", "-", payload=plan)
    assert actual["flacTrackCount"] == actual["subtitleTrackCount"] == 0
    receipt = next(row for row in cli("history")["records"] if row["origin"] == "split")
    assert receipt["jobId"] == actual["jobId"]
    assert [item["path"] for item in receipt["files"]] == [item["path"] for item in actual["outputs"]]
    job = receipt["jobId"]
    check = cli("history", "check", "--job", job)["result"]
    assert check["available"] == [True, True]
    assert cli("history", "check", "--query", "-", payload={"kind": "job", "jobId": job})["result"] == check
    export = ["history", "write-nfos", "--job", job, "--entries", "-"]
    first = {"fileIndex": 0, "showTitle": "Series", "episode": 17, "season": 1, "title": "A & B"}
    second = {**first, "fileIndex": 1, "episode": 18, "title": "Encore"}
    match = ["episodes", "match", "--job", job, "--show", "Series", "--season", "1",
             "--start", "17", "--catalog", "-"]
    rows = [{"episodeNumber": 18, "title": "Encore"}, {"episodeNumber": 17, "title": "A & B"}]
    catalog = {"season": 1, "episodes": rows}
    draft = cli(*match, payload=catalog)
    assert draft["complete"] and draft["requiresConfirmation"] and draft["entries"] == [first, second]
    assert not cli(*match, payload={**catalog, "season": 2}, success=False)["ok"]
    missing = cli(*match, payload={"episodes": rows[:1]})
    assert missing["entries"] == [second] and not missing["complete"]
    assert missing["unmatched"] == [{"fileIndex": 0, "reason": "missingNumber"}]
    duplicate = cli(*match, payload={"episodes": rows + rows[:1]})
    assert duplicate["entries"] == [first] and duplicate["unmatched"] == [{"fileIndex": 1, "reason": "duplicateNumber"}]
    conflict = cli(*match, "--assign", "0=18", payload=catalog)
    assert conflict["entries"] == [] and not conflict["complete"]
    assert [x["reason"] for x in conflict["unmatched"]] == ["duplicateAssignment"] * 2
    corrected = cli(*match, "--assign", "0=18", "--assign", "1=skip", payload=catalog)
    assert corrected["complete"] and corrected["entries"] == [dict(second, fileIndex=0)] and corrected["skipped"] == [1]
    assert not cli(*match, "--assign", "2=19", payload=catalog, success=False)["ok"]
    stale = Path(receipt["files"][0]["path"])
    previous = stale.stat()
    os.utime(stale, ns=(previous.st_atime_ns, previous.st_mtime_ns + 2_000_000_000))
    changed = cli(*match, payload=catalog)
    assert changed["entries"] == [second] and changed["unmatched"] == [{"fileIndex": 0, "reason": "changed"}]
    os.utime(stale, ns=(previous.st_atime_ns, previous.st_mtime_ns))
    print("PASS  Offline episode matching, compilation, exact numbering, missing files, ambiguity and manual overrides")
    assert not cli(*export, payload=[dict(first, path=str(movie))], success=False)["ok"]
    assert not cli(*export, payload=[first, first], success=False)["ok"]
    files = cli(*export, "--dry-run", payload=draft["entries"])["paths"]
    assert len(files) == 2 and all(not Path(path).exists() for path in files)
    assert cli(*export, payload=draft["entries"])["paths"] == files
    assert "<episode>18</episode>" in (root / "cli-split" / "B.nfo").read_text()
    assert "<title>A &amp; B</title>" in (root / "cli-split" / "A.nfo").read_text()
    assert not cli(*export, payload=[first], success=False)["ok"]
    forget = ["history", "forget", "--job", job]
    assert not cli(*forget, "--dry-run")["forgotten"]
    assert cli("history", "check", "--job", job)["result"] == check
    assert cli(*forget)["forgotten"]
    assert cli("history", "check", "--job", job)["result"] is None
    assert all(Path(path).is_file() and Path(path).with_suffix(".mkv").is_file() for path in files)
    print("PASS  CLI history, safe NFO preview and write, no overwrite, forget preserves media")
    preview = cli("disc", "rip", "--drive", "/dev/sr10", "--output", str(root / "dry"),
                  "--title", "smart", "--dry-run")
    assert preview["plan"]["selection"] == "smart" and not (root / "dry").exists()
    print("PASS  CLI lossless split receipt and device-free smart preview")
    file_source_capture(root, movie, names)


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.platform.startswith("linux") or not __debug__:
        raise SystemExit("Run on Linux with python3 check_media_workflow.py /path/to/blushift-linux-headless")
    PROGRAM = Path(sys.argv[1]).resolve(strict=True)
    previous = Path.cwd()
    with tempfile.TemporaryDirectory(prefix="blushift-media-") as tmp:
        sandbox = Path(tmp).resolve()
        for key in list(os.environ):
            if key.startswith(("BLUSHIFT_", "MKVTOOLNIX_")) or key in ("APPDATA", "LOCALAPPDATA"):
                del os.environ[key]
        os.environ.update(HOME=str(sandbox), TMPDIR=str(sandbox), LC_ALL="C.UTF-8")
        for key, name in (("DATA_HOME", "data"), ("CONFIG_HOME", "config"), ("CACHE_HOME", "cache"),
                          ("RUNTIME_DIR", "runtime"), ("STATE_HOME", "state")):
            (sandbox / name).mkdir(mode=0o700)
            os.environ["XDG_" + key] = str(sandbox / name)
        try:
            os.chdir(sandbox)
            workflow(sandbox)
        finally:
            os.chdir(previous)
