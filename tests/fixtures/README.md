# Preview regression fixtures

- `missing_preview.sai2`: a valid 64-byte SAI2 header with zero chunks, used
  to check the non-blocking export hint.
- `sai2_small_rgba.sai2` and `sai2_multi_tile_rgb.sai2`: synthetic SAI2
  containers copied from
  [MakarovMM96/TestProject](https://github.com/MakarovMM96/TestProject)
  (`tests/Sai2Recovery.Tests/Fixtures`). That project's `THIRD-PARTY-NOTICES.md`
  states these fixtures were produced by its libsai cross-check/builder and
  includes the MIT notice for Wunkolo/libsai. They contain generated gradient
  and flat-colour pixels, not personal artwork. Their decoded RGBA output is
  cross-checked against the upstream `expected-sha256.json` in
  `docs/phase6/decoder-crosscheck.txt`.
- `missing_preview.psb` and `missing_preview.psd`: tiny valid 8BPS headers with
  no preview resources, used to check export hints.
