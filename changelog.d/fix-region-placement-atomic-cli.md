### Fixed

- **VHDX declared regions are validated at open.** BAT and metadata regions
  must lie past the header section, be aligned to a megabyte boundary, fit
  inside the file and not overlap each other; a crafted overlap is refused
  before any log replay or write.
- **`img.vhdx read -o` stages output through a private temporary file.** The
  temporary name is unpredictable and created with `create_new` in the
  destination directory, so a pre-existing `.partial` symlink or file is
  neither followed nor truncated; an output path that aliases the image is
  refused.
