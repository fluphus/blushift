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
    assert cli("history")["records"] == []
    info = movie.stat()
    history = data / "capture-history"
    history.mkdir(mode=0o700, parents=True, exist_ok=True)
    receipt = history / "capture-bd-42.json"
    receipt.write_text(json.dumps({
        "version": 1, "jobId": "bd-42", "mode": "mkv", "finishedAt": "2026-01-02T03:04:05Z",
        "origin": "manual", "outcome": "success", "name": "Demo", "destination": str(movie.parent),
        "files": [{"path": str(movie), "sizeBytes": info.st_size, "modifiedMs": info.st_mtime_ns // 1_000_000,
                   "titleId": 7}], "titleIds": [7],
    }))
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
    plan["outputDir"] = str(root / "cli-split")
    actual = cli("split", "--plan", "-", payload=plan)
    receipt = next(row for row in cli("history")["records"] if row["origin"] == "split")
    assert receipt["jobId"] == actual["jobId"]
    assert [item["path"] for item in receipt["files"]] == [item["path"] for item in actual["outputs"]]
    preview = cli("disc", "rip", "--drive", "/dev/sr10", "--output", str(root / "dry"),
                  "--title", "smart", "--dry-run")
    assert preview["plan"]["selection"] == "smart" and not (root / "dry").exists()
    print("PASS  CLI lossless split receipt and device-free smart preview")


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
