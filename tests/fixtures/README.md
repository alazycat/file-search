# Test fixtures

`ntfs1-gen2.MFT` — a 96 KiB NTFS Master File Table dump used to test the MFT
reader without administrator rights.

Source: the [`mft`](https://github.com/omerbenamram/mft) crate's `samples/`
directory, licensed MIT/Apache-2.0 (same as this project's MIT). It contains a
small NTFS image's `$MFT` with raw/compressed/encrypted sample directories.
