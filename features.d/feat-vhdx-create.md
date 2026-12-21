## Writing

remove: Creating or resizing an image

| Creating a new, empty dynamic image | Supported | Unreleased (#201) | | `tests/cli/test-create.sh`, `qemu_validation.rs`, `synthetic.rs` |
| Creating an image above the 64 TiB maximum | Refused, and no file left behind | Unreleased (#203) | | `tests/cli/test-create.sh`, `synthetic.rs` |
| Resizing a dynamic image (grow, or shrink when no allocated data is cut off) | Supported | Unreleased (#204) | | `tests/synthetic.rs`, `qemu_validation.rs`, `tests/cli/test-resize.sh` |
| Setting mutable metadata (`virtual_size`, `PhysicalSectorSize`) | Supported | Unreleased (#205) | | `tests/synthetic.rs`, `tests/cli/test-set.sh` |

## Interfaces

remove: `img.vhdx` `create`, `resize`; `set` supported

| `img.vhdx` `create` | Supported | Unreleased (#201) | | `tests/cli/test-create.sh`, `tests/cli/test-docs.sh` |
| `img.vhdx` `resize` | Supported | Unreleased (#204) | | `tests/cli/test-resize.sh`, `qemu_validation.rs` |
| `img.vhdx` `set` | Supported | Unreleased (#205) | | `tests/cli/test-set.sh` |
