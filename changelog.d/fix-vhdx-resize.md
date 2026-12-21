### Added

- **`VhdxReader::resize` and `img.vhdx <image> resize <size>` resize a
  dynamic VHDX** (#204). Growing extends the BAT with NotPresent entries so
  the new tail reads as zeros, relocating the BAT to the tail when its
  region is too short, and replaying the dirty log before resizing.
  Shrinking refuses when allocated data would be cut off. Zero,
  non-512-byte-aligned and above-64-TiB sizes are refused without changing
  the image.
