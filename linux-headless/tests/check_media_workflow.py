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
import wave
import zlib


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


def check_flac_split(root, plan, ipc):
    # Ask the installed tool directly. Do not assume all future versions will
    # have the same track limitations as MKVToolNix 92 and 97.
    subprocess.run([tool("flac"), "--silent", "tone.wav"], check=True, timeout=20)
    source = root / "audio.mkv"
    subprocess.run([tool("mkvmerge"), "-q", "-o", source, "tone.flac"], check=True, timeout=20)
    probe = subprocess.run(
        [tool("mkvmerge"), "-q", "-o", "probe.mkv", "--split",
         "parts:00:00:00-00:00:03.800,00:00:03.800-", source],
        text=True, capture_output=True, timeout=20, env={**os.environ, "LC_ALL": "C.UTF-8"},
    )
    target = root / "audio-out"
    request_plan = {**plan, "sourceMkv": str(source), "outputDir": str(target)}
    before = source.read_bytes(), cli("history")["records"]
    if probe.returncode in (0, 1):
        result = ipc("chapter_mkv_split", request=request_plan)
        assert len(result["outputs"]) == 2 and source.read_bytes() == before[0]
        for item in result["outputs"]:
            tracks = json.loads(subprocess.check_output([tool("mkvmerge"), "-J", item["path"]]))["tracks"]
            assert tracks[0]["properties"]["codec_id"] == "A_FLAC"
        ipc("capture_history_forget", jobId=result["jobId"])
        assert cli("history")["records"] == before[1]
        print("PASS  Installed mkvmerge supports FLAC splitting and both parts retain the track")
        return
    assert "cannot be split" in probe.stdout + probe.stderr, probe
    errors = [
        cli("split", "--plan", "-", payload=request_plan, success=False)["error"],
        ipc("chapter_mkv_split", False, request=request_plan),
    ]
    assert errors[0]["exit_code"] == 5
    assert errors[0]["code"] == "MKV_SPLIT_UNSUPPORTED_TRACK", errors[0]
    # The HTTP API uses lowercase codes. The WebUI bridge restores [CODE] for the app.
    assert errors[1]["code"] == "mkv_split_unsupported_track", errors[1]
    assert not target.exists() or not any(target.iterdir())
    assert (source.read_bytes(), cli("history")["records"]) == before
    print("PASS  CLI and WebUI report unsupported tracks without changing media or history")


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
        check_flac_split(root, plan, ipc)
        names[2] = "Encore"
        chapters = [dict(startNs=t, name=name) for t, name in zip(times, names)]
        ipc("chapter_apply", mkvPath=str(movie), chapters=chapters)
        check_timeline(ipc("chapter_scan", source=str(movie)), names, times)
        check = ipc("capture_history_check", query={"kind": "job", "jobId": "bd-42"})
        assert check["available"] == [True]
        result = ipc("chapter_mkv_split", request=plan)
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
