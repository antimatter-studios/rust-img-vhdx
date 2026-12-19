### Fixed

- **The creator refuses a virtual size above the 64 TiB VHDX maximum** (#203).
  `VhdxReader::create` returns `Error::Corrupt` and `img.vhdx create` exits 1
  without leaving a file, matching `qemu-img`'s maximum of 64TB.
