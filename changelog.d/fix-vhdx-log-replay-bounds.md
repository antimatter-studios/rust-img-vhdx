### Fixed

- **VHDX log replay stays within a bounded budget.** A zero descriptor may
  span at most one maximum-size block, and a chain's total writes and
  growth are limited to the image's current size, one maximum-size block
  and the bytes the chain occupies in the log (never more than two blocks
  in all). An oversized chain is refused before the device is written or
  extended.
- **`img.vhdx info` and `read` do not materialise zero runs.** The
  in-memory overlay records whole-page zero writes sparsely instead of
  reading and storing every 4 KiB page of the range.
