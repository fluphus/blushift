# Reference data for CD read-offset calibration

[EAC-REFERENCE-DISCS.csv](EAC-REFERENCE-DISCS.csv) contains 911 reference disc entries derived from the read-only data section of Exact Audio Copy 1.8. The table was exported on 2026-11-29 in virtual address order. The original table starts at `0x006B9464` and has 196 bytes per record. The [Rust reader](../src/cd/eac_reference.rs) embeds the CSV at build time.

Exact Audio Copy is copyright Andre Wiethoff. Blushift's GPL license does not grant rights to this data. Separate permission to redistribute the table has not been established. See [NOTICE](../../../NOTICE).

## Integrity

| Item | SHA-256 |
| --- | --- |
| Source EAC executable | `a169a5cad41cc341f2b108d8a38eaf957c817df1f971ac13aa1fb731f957a204` |
| Original binary table | `a892b8d935e1a8b3272af0ceaa4f13e46dc2e998e72569fe3c2e14e8efe6c86b` |
| CSV, including UTF-8 BOM | `2996097aafc2c4602ea74e0d393587e5a31654613367179aa50b7e436810c78d` |

## CSV fields

| Name | Meaning |
| --- | --- |
| `index` | Zero-based entry number |
| `va` | Original virtual address in hexadecimal, retained for provenance |
| `title` | Disc title, including any original leading spaces. Fields containing commas are quoted. |
| `disc_id` | Hexadecimal CDDB DiscID. More than one pressing can have the same ID. |
| `pattern_hex` | The 32-byte PCM fingerprint in byte order as 64 hexadecimal characters |
| `extra` | Optional 13-digit barcode. An all-zero value is a placeholder. |

## Overrides and interpretation

`BLUSHIFT_EAC_REFERENCE_DISCS` selects a replacement CSV at runtime. An invalid override returns an error. The built-in copy remains part of the binary even when an override is used.

The measurement uses a 40-sector PCM window. `BLUSHIFT_EAC_REFERENCE_ZERO_PAIR` changes the reference point, which defaults to `11079 = 11760 − 681` stereo sample pairs. This baseline has not been confirmed against a physical reference disc. Pressing differences and the original capture drive may affect the result. Check tentative readings against AccurateRip or a known drive offset before accepting them.
