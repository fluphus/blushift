# Disc matching and rip history

Blushift compares the title list with a local snapshot of [TheDiscDb/data](https://github.com/TheDiscDb/data). This step works offline. It does not send a disc ID, filename, screenshot or title list to TheDiscDB. Searching Bangumi or TMDB and asking an AI model to read a menu are separate actions.

## Pick a version

| What you see | A useful starting point |
| --- | --- |
| A movie or standalone OVA | Check the main feature, running time and audio tracks. If two cuts have similar lengths, choose the edition you want. |
| Regular episodes and OVAs | Use the season selector to switch between regular episodes and specials. Check the number manually for an unnumbered OVA. |
| Short episodes or a collection of shorts | Check the suggested titles before saving. A short-only disc always waits for review in Smart mode. |
| Individual episodes and a continuous cut | Review the episode numbers. Select the individual files for a media library or keep the continuous cut for uninterrupted playback. |
| Several episodes in one playlist | Keep the MKV. Open Lossless Split and check the chapter boundaries before exporting. |
| A concert | Keep one MKV and open Chapter / Track Naming. Use embedded names, disc metadata, a pasted set list or menu OCR. Reorder the names independently of the times. |

The snapshot includes editions where the first episode on a disc is not episode 1. For instance, one *Frieren* disc has episodes 17–22 and a continuous playlist. One *Neon Genesis Evangelion* playlist spans episodes 1–7. *Hans Zimmer Live in Prague* has a listing with 41 chapters. A different release of the same work may have a different layout.

Some bonus discs include shorts. One *Fullmetal Alchemist: Brotherhood* bonus disc lists S00E01, S00E02 and S00E05–12. The gaps are intentional. An *Elfen Lied* disc lists episodes 8–13 and an unnumbered OVA as an extra. Blushift keeps the OVA in the suggested selection and asks you to review it. It never assigns it episode 14.

An episode of *Bluey* can be just seven minutes long. If every title is shorter than ten minutes, the scanner looks for at least two episodes or shorts of different sizes, each at least two minutes long and 32 MiB. One shared trailer is insufficient. The same physical layout can also appear in different editions. Two *Doctor Who* collections label the same bonus footage differently. Conflicting catalog labels cannot break a tie between identical layouts.

A split suggestion uses real chapter starts. It requires an evenly divisible chapter count and episode lengths within 15% of the mean. Check credits, recaps and bonus material. You can set boundaries manually. A cut between video keyframes moves to the next keyframe. Writing names changes the selected MKV in place. Back it up first if needed.

Blushift copies the video and keeps non-FLAC audio in its original codec. For embedded FLAC, it uses `mkvextract` and `flac` to cut each track at the sample nearest the actual video boundary. It preserves the initial delay and checks the lossless result after remuxing. If the FLAC timestamps jump or drift from the sample clock, the export stops to avoid losing sync. With audio alone it uses the requested times. This needs extra temporary space on the output volume. You can cancel before the files are published.

If a line starts in one episode and ends in the next, each file gets the part visible during that episode. This works for SRT, ASS, SSA, WebVTT and Blu-ray PGS. For example, a caption from 1.850 to 2.250 seconds at a 2.002-second cut ends at 2.002 in the first file and runs from 0 to 0.248 in the next. Check other subtitle formats manually. See [required tools](DEPENDENCIES.md).

## What the match means

1. The scanner reads title details. A Blu-ray's own `BDMV/META/DL/bdmt_*.xml` can provide a localized title and disc number independently of the catalog.
2. The local size index narrows the candidates. A match checks the source, exact byte count, duration in seconds and ordered segment sequence. For DVD entries, both segment fields may be absent. A major title that cannot be matched rules out that candidate. Tied best candidates leave the edition unset. When the largest feature agrees on source, size and duration but the segments are missing or inconsistent, Smart mode asks for review. A label or catalog ID alone is insufficient.
3. To recognize a continuous cut, the engine compares ordered segments, lengths, sizes and stream summaries. A short ending clip may follow the last episode. Numbered episodes can appear in a different order from the MakeMKV title IDs.
4. Smart selection stops for ambiguous choices, incomplete scans, suspect title clusters and recognized existing outputs. A match is still a suggestion. Check language, branching, angles and alternate cuts before using automation on an unfamiliar edition.

The full snapshot has 7,739 disc entries and 345,067 titles. Only some titles have human metadata. The 38,741 nonempty chapter names cover 3,032 titles. A missing entry does not prevent manual selection, naming, OCR or splitting.

## Automatic jobs

Enable automation and the relevant disc types. For example, the following excerpt makes one Linux drive identify discs only and another wait for title selection. Merge it into your settings and specify an absolute output directory before enabling jobs.

```json
{
  "mode": "mkv",
  "mkvScope": "smart",
  "drivePolicies": {
    "slot:sr0": "observe",
    "slot:sr1": "review"
  }
}
```

| Drive action | Value | On insertion |
| --- | --- | --- |
| Use Global Settings | `inherit` or no entry | Use the global rules. |
| Identify Only | `observe` | Recognize the disc and wait. |
| Back Up Entire Disc | `backup` | Request a video disc backup. |
| Smart MKV Backup | `smart` | Save recommended titles, pausing for review when necessary. |
| Choose Titles Each Time | `review` | Wait for a manual video selection. |

Use the drive page to bind settings to the reported `policyKey`. When a stable device identifier is available, the key is a digest. Devices with no usable identifier, including common USB bridge placeholders, fall back to the slot. A slot rule applies to whatever drive occupies that position. Examples are `slot:F` on Windows and `slot:sr10` on Linux. The CLI rejects invalid keys. Automatic jobs still respect the master switch, enabled media types and concurrency limit.

A pending selection holds no worker slot. Confirming enqueues a fresh scan before saving. Ejecting the disc, changing the relevant settings or restarting the service can invalidate a request. Unanswered requests expire after 24 hours. In a one-shot run, inspect each result for `HEADLESS_REVIEW_REQUIRED`. See [Linux server setup](LINUX-HEADLESS.md) and the [interface reference](COMMAND-CONTRACT.md).

## Resume after ejecting

Open **Rip history** or run `blushift-cli history --json`. Automatic jobs record the final destination after staging. Local receipts include output paths, timestamps, file sizes and any verified title associations. Keep the data folder private. The normal location is `%LOCALAPPDATA%\Blushift\capture-history` on Windows or `$XDG_DATA_HOME/Blushift/capture-history` on Linux, falling back to `$HOME/.local/share/Blushift/capture-history`. In the [Compose deployment](DOCKER.md) this is under `/config/Blushift`.

A duplicate hint opens the corresponding entry. The list refreshes when a job finishes or the window regains focus. If another entry is open, you can keep its edits or switch explicitly. An unavailable audio file has no playback button.

A successful split adds a separate entry with the exported files, even if the source was opened manually. For an episode, click its title to correct it or supply a missing name. The desktop app, a writable WebUI and the [CLI](../linux-headless/README.md#episode-lookup-and-corrections) can add an NFO beside a verified MKV. Existing NFOs are preserved.

To resume from a terminal, run `history check --job ID --json` and read the file indices from `result.record.files`. Run `chapter review --job ID --file-index 0 --json` for the first file. Only an unchanged MKV with an unambiguous title binding receives disc suggestions. Use `episodes match` for individual episodes or review `split.suggestedCuts` on a continuous title. Review the generated draft before writing.

The list reads up to 250 recent receipts within a 12 MiB budget. Removing an entry deletes its receipt only. A matching MKV layout and title selection can trigger a duplicate warning if the previous job succeeded and the outputs still match their recorded sizes and modification times. This check does not compare the media bytes. A CD table of contents can be shared by different pressings, so treat that match as a hint.

Open a saved MKV to read a single linear edition's chapter timeline without the original disc. Names from a matched listing can fill gaps when chapter counts agree. Existing names and manual edits take precedence. Blushift tracks its own successful in-place chapter edits for files that matched their receipts before writing. A checksum list created at capture time still describes the original bytes. If a file moved or was edited externally, open the current file directly and check its timeline. When the MKV has no usable chapters, choose the corresponding playlist. Save menu images before ejecting if you plan to use [OCR](CHAPTER-OCR.md).

## Reproduce the catalog

The [manifest](../crates/blushift-engine/data/disc-catalog/manifest.json) records the upstream commit, counts and SHA-256 digests. See the original [MIT license](../crates/blushift-engine/data/disc-catalog/LICENSE) and [NOTICE](../NOTICE). The Python generator uses only the standard library. Ordinary builds use the checked-in ZIP.

```sh
python3 -B -m unittest discover -s tools/disc-catalog -v
python3 -B tools/disc-catalog/build_catalog.py --archive /path/to/pinned-source.tar.gz --output /tmp/blushift-catalog
```

Omit `--archive` to download the pinned source from GitHub. The generator skips bundle references and keeps empty chapter positions to preserve numbering. Compare the output with the checked-in files before changing the snapshot. Run the catalog tests and engine selection tests together when updating the data.
