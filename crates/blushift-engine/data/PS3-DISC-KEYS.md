# PS3 disc keys

[ps3-disc-keys.bin](ps3-disc-keys.bin) is the offline snapshot used by the [PS3 backup engine](../src/platforms/ps3_keys.rs). It contains no game files, filenames or disc IDs.

The [Redump PS3 archive](http://redump.org/keys/ps3/) dated 2026-06-14 contains 4,447 records. The snapshot stores the 4,220 distinct 16-byte values in ascending byte order, with no header or padding.

- Size in bytes — 67,520
- SHA-256 — `57da4b6433f6e83510ebcd47c2b0b32a9178a251761af89e182b65f4926f2dc4`

The checksum identifies this snapshot. The upstream download uses plain HTTP. No separate redistribution license was found for the data. See [NOTICE](../../../NOTICE).
