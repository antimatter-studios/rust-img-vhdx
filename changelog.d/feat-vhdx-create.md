### Added

- **`img.vhdx create` and `VhdxReader::create` write an empty dynamic VHDX**
  (#200). The creator writes 1 MiB payload blocks, 512-byte logical sectors,
  a 1 MiB log region, NotPresent BAT entries, the required metadata items and
  both valid header and region-table slots with CRC-32C.
- **`img.vhdx <image> create <size>` refuses zero, non-sector-multiple sizes
  and existing files** (#200). `resize` and `set` remain `not implemented`
  (exit 3).
