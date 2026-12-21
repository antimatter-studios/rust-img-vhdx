### Added

- **`VhdxReader::set_metadata` and `img.vhdx <image> set <KEY> <VALUE>`
  change existing mutable VHDX metadata** (#205). `virtual_size` delegates
  to `VhdxReader::resize`, keeping the BAT and virtual-disk view consistent;
  `vhdx.physical_sector_size` updates the PhysicalSectorSize item through
  the log with header rotation. Unknown keys, malformed values and immutable
  items are refused with a nonzero non-3 status and leave the image
  byte-for-byte unchanged.
