"""Small, offline MKV fixtures for check_media_workflow.py."""

import base64
import json
import math
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import wave
import zlib


# One 16x16 VP8 keyframe, repeated at 25 fps without a video encoder.
KEYFRAME = bytes.fromhex("30 01 00 9d 01 2a 10 00 10 00 0e c0 fe 25 a4 00 03 70 00 00 00 00")
# PGS object 0, first and last fragment, 2x2 pixels of palette index 1.
PGS_OBJECT = bytes.fromhex("00 00 00 c0 00 00 0c 00 02 00 02 01 01 00 00 01 01 00 00")
PGS_PALETTE = bytes([0, 0, 1, 235, 128, 128, 255])
# Two 16-frame TrueHD sync groups from synthetic stereo silence. Recreate with
# ffmpeg -f lavfi -i anullsrc=cl=stereo:r=48000 -frames:a 32 -c:a truehd -strict -2 -f truehd -
# Use the first two complete sync groups. Tests require no encoder or external media.
TRUEHD = zlib.decompress(base64.b64decode(
    b"eNpz0Ph/40dR/i6GgAWM24MYgKCnXkCEAQpMNBTEP75iYGAUAHIYORyAJHNWE0sDI7MCg0MDg4qD4ZUS"
    b"JgYGNqu+BqBcA0PSuQXsDAwJLBMdGgSYGF7dcmBl0EhgcmB4KbuBlSEAwhJgZaiAsICyCyCsBawMJ+Cy"
    b"HyCsBFZGCZheRgeYLGMGXHYChHWAlXEHXPYBzGQmDgjrAyuTAYT1QIMpgpBPmRqQffoDj0+LGhjYmRoQ"
    b"Pn3AyrQC5gqmCzB3M/2AuYJZASbL7AHzM3MBzAfMM+CyB2B6mV/AWCwCMFkWC5gOlgSYKSwdcNkNEBYA"
    b"3aN1/A=="
))
RAW = ("--force-raw-format", "--endian=little", "--sign=signed")


def run(program, *args, data=None):
    return subprocess.check_output([program, *args], input=data, timeout=30,
                                   env={**os.environ, "LC_ALL": "C.UTF-8"})


def sound(rate, bits, channels):
    # A different rising tone on each channel. Both halves and the low bits differ.
    raw = bytearray()
    for i in range(4 * rate):
        t = i / rate
        for channel in range(channels):
            phase = (211 + 73 * channel) * t + 7.35 * t * t
            sample = round((1 << (bits - 2)) * math.sin(math.tau * phase))
            raw.extend(sample.to_bytes(bits // 8, "little", signed=True))
    return bytes(raw)


def pgs():
    def segment(ms, kind, payload=b""):
        return struct.pack(">2sIIBH", b"PG", ms * 90, 0, kind, len(payload)) + payload

    # Show a white square, then clear it. Each display set ends with an END segment.
    show = struct.pack(">HHBHBBBB", 1920, 1080, 0x30, 0, 0x80, 0, 0, 1) + bytes(8)
    clear = struct.pack(">HHBHBBBB", 1920, 1080, 0x30, 1, 0, 0, 0, 0)
    return (segment(1750, 0x16, show) + segment(1750, 0x17, struct.pack(">BBHHHH", 1, 0, 0, 0, 2, 2))
            + segment(1750, 0x14, PGS_PALETTE) + segment(1750, 0x15, PGS_OBJECT) + segment(1750, 0x80)
            + segment(2250, 0x16, clear) + segment(2250, 0x80))


def make_sources(root):
    pcm = {}
    for rate, bits, channels in [(48000, 24, 6), (44100, 16, 2)]:
        raw = sound(rate, bits, channels)
        pcm[rate, bits, channels] = raw
        run("flac", "-s", "--verify", *RAW, f"--sample-rate={rate}", f"--bps={bits}",
            f"--channels={channels}", f"--input-size={len(raw)}",
            "-o", root / f"{channels}.flac", "-", data=raw)
    run("mkvmerge", "-q", "-o", root / "audio.mkv",
        "--language", "0:jpn", "--track-name", "0:Main 5.1", "--default-track-flag", "0:1", root / "6.flac",
        "--language", "0:eng", "--track-name", "0:Stereo", "--default-track-flag", "0:0", root / "2.flac")
    with wave.open(str(root / "pcm.wav"), "wb") as audio:
        audio.setparams((2, 2, 44100, 0, "NONE", "not compressed"))
        audio.writeframes(pcm[44100, 16, 2])
    with (root / "video.ivf").open("wb") as video:
        video.write(struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, b"VP80", 16, 16, 25, 1, 100, 0))
        for i in range(100):
            video.write(struct.pack("<IQ", len(KEYFRAME), i) + KEYFRAME)
    (root / "text.srt").write_text(
        "1\n00:00:00,250 --> 00:00:00,750\nFirst\n\n"
        "2\n00:00:01,500 --> 00:00:02,750\n跨集字幕\n\n"
        "3\n00:00:03,250 --> 00:00:03,750\nSecond\n\n", encoding="utf8")
    (root / "text.ass").write_text(
        "[Script Info]\nScriptType: v4.00+\n[Events]\n"
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
        "Dialogue: 0,0:00:01.25,0:00:02.50,Default,,0,0,0,,同一行,字幕\n", encoding="utf8")
    (root / "image.sup").write_bytes(pgs())
    for name, audio_file in [("movie", "audio.mkv"), ("plain", "pcm.wav")]:
        run("mkvmerge", "-q", "-o", root / f"{name}.mkv", root / "video.ivf", root / audio_file,
            "--language", "0:chi", root / "text.srt", root / "text.ass", root / "image.sup")
    # The video cut at 2 s falls six access units into the first group.
    # A second pass through the TrueHD parser used to discard those that
    # followed the cut up to the second major sync.
    (root / "silence.thd").write_bytes(TRUEHD)
    run("mkvmerge", "-q", "-o", root / "sync.mkv", root / "movie.mkv",
        "--sync", "0:1995", root / "silence.thd")
    # Two tracks with different restart intervals share one presentation origin.
    run("mkvmerge", "-q", "-o", root / "dual.mkv", root / "sync.mkv",
        "--sync", "0:1992", root / "silence.thd")
    # A single, delayed 32-bit source track. Some MKVToolNix distributions
    # can extract all its PCM but collapse it into one incorrectly timed block
    # when importing raw FLAC. The independent VP8 video sets the file length.
    high = sound(48000, 32, 2)
    pcm[48000, 32, 2] = high
    run("flac", "-s", "--verify", *RAW, "--sample-rate=48000", "--bps=32", "--channels=2",
        f"--input-size={len(high)}", "-o", root / "high.flac", "-", data=high)
    (root / "lyrics.vtt").write_text(
        "WEBVTT\n\nabc\n00:00:01.310 --> 00:00:02.199 align:start position:20%\n"
        "<b>歌詞 &amp; English</b>\n\n", encoding="utf8")
    (root / "markers.txt").write_text(
        "CHAPTER01=00:00:00.000\nCHAPTER01NAME=First\nCHAPTER02=00:00:02.000\nCHAPTER02NAME=Second\n",
        encoding="ascii")
    run("mkvmerge", "-q", "--chapters", root / "markers.txt", "-o", root / "high.mkv",
        root / "video.ivf", "--sync", "0:120", root / "high.flac", root / "lyrics.vtt")
    return pcm


def make_boundary_source(root):
    # One compressed subtitle spans four episodes. A second one overlaps the
    # middle two. The adjacent SRT cues end exactly on the video boundaries.
    ssa = root / "styled.ssa"
    ssa.write_text(
        "[Script Info]\nScriptType: v4.00\n[V4 Styles]\n"
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, "
        "Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\n"
        "Style: Default,Arial,16,16777215,16777215,65535,0,-1,0,1,2,0,2,10,10,10,0,1\n[Events]\n"
        "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
        "Dialogue: Marked=0,0:00:00.99,0:00:03.55,Default,話者,0,0,0,,{\\i1}切点,继续\\NLine 2\n"
        "Dialogue: Marked=0,0:00:01.50,0:00:02.50,Default,,0,0,0,,Overlap\n", encoding="utf8")
    srt = root / "boundary.srt"
    srt.write_text("".join(
        f"{i + 1}\n00:00:0{i},000 --> 00:00:0{i + 1},000\nEpisode {i + 1}\n\n"
        for i in range(4)), encoding="utf8")
    movie = root / "boundary.mkv"
    run("mkvmerge", "-q", "-o", movie, root / "video.ivf", "--language", "0:jpn", "--compression", "0:zlib",
        "--forced-display-flag", "0:1", "--track-name", "0:歌詞", ssa, "--language", "0:eng", srt)
    return movie


def check_text_boundaries(source, paths):
    tracks = layout(source)
    assert len(paths) == 4 and tracks[1][0] == "S_TEXT/SSA"
    for i, path in enumerate(paths):
        assert layout(path) == tracks
        assert json.loads(run("mkvmerge", "-J", path))["tracks"][1]["properties"]["forced_track"]
        ssa, srt = path.with_suffix(".ssa"), path.with_suffix(".srt")
        run("mkvextract", "-q", path, "tracks", f"1:{ssa}", f"2:{srt}")
        styled = ssa.read_text(encoding="utf-8-sig")
        expected = ["0:00:00.99,0:00:01.00", "0:00:00.00,0:00:01.00",
                    "0:00:00.00,0:00:01.00", "0:00:00.00,0:00:00.55"][i]
        assert "Style: Default,Arial,16" in styled and expected in styled
        assert "話者" in styled and r"{\i1}切点,继续\NLine 2" in styled
        assert styled.count("Dialogue:") == [1, 2, 2, 1][i]
        assert ("Overlap" in styled) == (i in (1, 2))
        tick = srt.read_text(encoding="utf-8-sig")
        assert tick.count("-->") == 1 and f"00:00:00,000 --> 00:00:01,000\nEpisode {i + 1}" in tick, tick


def check_high_resolution(source, paths, pcm):
    raw = pcm[48000, 32, 2]
    # The first 120 ms are an audio delay, not missing samples or silence to add.
    cut = 1880 * 48 * 8
    for i, path in enumerate(paths):
        assert layout(path) == layout(source)
        with tempfile.TemporaryDirectory(dir=source.parent) as tmp:
            folder = Path(tmp)
            flac = folder / "audio.flac"
            vtt = folder / "lyrics.vtt"
            times = folder / "times"
            run("mkvextract", "--quiet", path, "tracks", f"1:{flac}", f"2:{vtt}",
                "timestamps_v2", f"1:{times}")
            assert run("flac", "-s", "-d", "-c", *RAW, flac) == (raw[:cut] if i == 0 else raw[cut:])
            pts = [float(row) for row in times.read_text(encoding="utf-8-sig").splitlines()
                   if not row.startswith("#")]
            assert len(pts) > 2 and pts[0] == (120 if i == 0 else 0), pts
            assert abs(pts[-1] - (2000 if i == 0 else 2120)) <= 1, pts
            text = vtt.read_text(encoding="utf-8-sig")
            time = ["00:00:01.310 --> 00:00:02.000", "00:00:00.000 --> 00:00:00.199"][i]
            assert f"abc\n{time} align:start position:20%\n<b>歌詞 &amp; English</b>" in text, text


def check_subtitles(folder, index):
    srt = (folder / "sub.srt").read_text(encoding="utf-8-sig")
    lines = [line for line in srt.splitlines() if line and not line.isdigit()]
    assert lines == [
        ["00:00:00,250 --> 00:00:00,750", "First", "00:00:01,500 --> 00:00:02,000", "跨集字幕"],
        ["00:00:00,000 --> 00:00:00,750", "跨集字幕", "00:00:01,250 --> 00:00:01,750", "Second"],
    ][index], srt
    ass = (folder / "sub.ass").read_text(encoding="utf-8-sig")
    events = [line.split(",", 9) for line in ass.splitlines() if line.startswith("Dialogue:")]
    assert len(events) == 1 and events[0][9] == "同一行,字幕", ass
    assert events[0][1:3] == [["0:00:01.25", "0:00:02.00"], ["0:00:00.00", "0:00:00.50"]][index], ass

    # A clear alone on the second side doesn't display anything. Check the bitmap too.
    data = (folder / "sub.sup").read_bytes()
    assert PGS_OBJECT in data and PGS_PALETTE in data
    compositions = []
    while data:
        magic, pts, _, kind, size = struct.unpack_from(">2sIIBH", data)
        assert magic == b"PG" and len(data) >= 13 + size
        if kind == 0x16:
            assert size >= 11
            compositions.append((pts, data[13 + 10]))  # PTS in 90 kHz ticks, object count
        data = data[13 + size:]
    start, end = [(1750, 2000), (0, 250)][index]
    assert compositions == [(start * 90, 1), (end * 90, 0)], compositions


def layout(movie):
    fields = ("codec_id", "language", "track_name", "default_track",
              "audio_sampling_frequency", "audio_bits_per_sample", "audio_channels")
    return [tuple(t["properties"].get(key) for key in fields)
            for t in json.loads(run("mkvmerge", "-J", movie))["tracks"]]


def check_joined(source, path, pcm):
    """Two ranges in one file. A gap inside an ASS event must not repeat its ReadOrder."""
    tracks = layout(source)
    assert layout(path) == tracks
    with tempfile.TemporaryDirectory(dir=source.parent) as tmp:
        folder = Path(tmp)
        run("mkvextract", "--quiet", path, "tracks", "--raw", f"0:{folder / 'video'}",
            f"1:{folder / '1.flac'}", f"2:{folder / '2.flac'}", f"3:{folder / 'sub.srt'}",
            f"4:{folder / 'sub.ass'}", f"5:{folder / 'sub.sup'}")
        assert (folder / "video").read_bytes() == KEYFRAME * 80
        run("mkvextract", "--quiet", path, "timestamps_v2", f"0:{folder / 'times'}")
        times = (folder / "times").read_text(encoding="utf-8-sig").splitlines()
        # timestamps_v2 also includes the end of the final frame.
        assert [float(line) for line in times if not line.startswith("#")] == list(range(0, 3201, 40))
        for i in (1, 2):
            rate, bits, channels = tracks[i][4:]
            raw = pcm[rate, bits, channels]
            bps = rate * channels * (bits // 8)
            decoded = run("flac", "-s", "-d", "-c", *RAW, folder / f"{i}.flac")
            assert decoded == raw[:bps * 16 // 10] + raw[bps * 24 // 10:]
        srt = (folder / "sub.srt").read_text(encoding="utf-8-sig")
        assert srt.count("跨集字幕") == 1 and "00:00:01,500 --> 00:00:01,950" in srt, srt
        assert "00:00:02,450 --> 00:00:02,950" in srt
        ass = (folder / "sub.ass").read_text(encoding="utf-8-sig")
        assert ass.count("Dialogue:") == 1 and "0:00:01.25,0:00:01.70," in ass and "同一行,字幕" in ass
        # The only PGS display was wholly inside the removed interval. Keep the empty track.
        assert (folder / "sub.sup").read_bytes() == b""


def check_preroll(source, paths, pcm, lead_ms):
    expected = layout(source)
    audio_ids = [i for i, t in enumerate(expected) if t[0] == "A_TRUEHD"]
    with tempfile.TemporaryDirectory(dir=source.parent) as tmp:
        folder = Path(tmp)
        for i, path in enumerate(paths):
            assert layout(path) == expected
            tracks = json.loads(run("mkvmerge", "-J", path))["tracks"]
            if i:
                assert all(abs(t["properties"]["minimum_timestamp"] - lead_ms * 1_000_000) <= 1_000_000
                           for j, t in enumerate(tracks) if j not in audio_ids)
            for j, (codec, _, _, _, rate, bits, channels) in enumerate(expected):
                if codec == "A_TRUEHD":
                    for f, name in [(source, "ref"), (path, "cut")]:
                        run("mkvextract", "-q", f, "tracks", "--raw", f"{j}:{folder / name}")
                    raw = (folder / "ref").read_bytes()
                    body = (folder / "cut").read_bytes()
                    assert body and raw.startswith(body) and body[4:8] == bytes.fromhex("f8726fba")
                    # The source has a single group before the cut. Starting the
                    # second file at its previous sync recovers every byte.
                    assert (body == raw) == bool(i)
                elif codec == "A_FLAC":
                    flac = folder / "check.flac"
                    run("mkvextract", "-q", path, "tracks", f"{j}:{flac}")
                    frames = run("flac", "-s", "-d", "-c", *RAW, flac)
                    raw = pcm[rate, bits, channels]
                    assert frames == (raw[len(raw)//2:] if i else raw[:len(raw)//2])
                elif codec == "S_TEXT/UTF8" and i:
                    srt = folder / "check.srt"
                    run("mkvextract", "-q", path, "tracks", f"{j}:{srt}")
                    assert f"00:00:00,{lead_ms:03} --> 00:00:00,{750+lead_ms:03}" in srt.read_text(encoding="utf-8-sig")
                elif codec == "S_HDMV/PGS" and i:
                    sup = folder / "check.sup"
                    run("mkvextract", "-q", path, "tracks", f"{j}:{sup}")
                    data = sup.read_bytes()
                    assert PGS_OBJECT in data and struct.unpack_from(">I", data, 2)[0] == lead_ms * 90
                elif codec == "V_VP8":
                    raw = folder / "video"
                    run("mkvextract", "-q", path, "tracks", "--raw", f"{j}:{raw}")
                    assert raw.read_bytes() == KEYFRAME * 50


def check_parts(source, paths, pcm, cut_ms):
    expected = layout(source)
    codecs = [track[0] for track in expected]
    names = {"V_VP8": "video.vp8", "A_PCM/INT/LIT": "stereo.pcm", "A_TRUEHD": "audio.thd",
             "S_TEXT/UTF8": "sub.srt", "S_TEXT/ASS": "sub.ass", "S_HDMV/PGS": "sub.sup"}
    stereo, truehd = [], []
    for index, path in enumerate(paths):
        actual = layout(path)
        assert actual == expected, (path, actual, expected)
        with tempfile.TemporaryDirectory(dir=source.parent) as tmp:
            folder = Path(tmp)
            specs = []
            for i, codec in enumerate(codecs):
                if codec in ("V_VP8", "A_PCM/INT/LIT", "A_TRUEHD"):
                    specs.append("--raw")
                name = f"{i}.flac" if codec == "A_FLAC" else names[codec]
                specs.append(f"{i}:{folder / name}")
            run("mkvextract", "--quiet", path, "tracks", *specs)
            if "V_VP8" in codecs:
                assert (folder / "video.vp8").read_bytes() == KEYFRAME * 50, path
                check_subtitles(folder, index)
            if "A_PCM/INT/LIT" in codecs:
                stereo.append((folder / "stereo.pcm").read_bytes())
            if "A_TRUEHD" in codecs:
                truehd.append((folder / "audio.thd").read_bytes())
            for i, (codec, _, _, _, rate, bits, channels) in enumerate(expected):
                if codec != "A_FLAC":
                    continue
                flac = folder / f"{i}.flac"
                run("flac", "-s", "-t", flac)
                decoded = run("flac", "-s", "-d", "-c", *RAW, flac)
                raw = pcm[rate, bits, channels]
                offset = rate * cut_ms // 1000 * channels * (bits // 8)
                wanted = raw[:offset] if index == 0 else raw[offset:]
                assert decoded == wanted, (path, i, len(decoded), len(wanted))
    # Pass-through PCM may split on packet boundaries. No samples may be lost or repeated.
    if stereo:
        assert all(stereo) and b"".join(stereo) == pcm[44100, 16, 2]
    if truehd:
        # 82 and 97 omit the last 10-byte access unit when *creating* the
        # input from a raw stream. The MKV being split is the reference.
        track = codecs.index("A_TRUEHD")
        raw = source.with_suffix(".thd")
        run("mkvextract", "-q", source, "tracks", "--raw", f"{track}:{raw}")
        original = raw.read_bytes()
        assert original in (TRUEHD, TRUEHD[:-10])
        assert all(truehd) and b"".join(truehd) == original, list(map(len, truehd))
