## Writing

remove: Creating or resizing an image

| Creating, resizing or setting metadata on an image | Supported | Unreleased (#205) | | `tests/cli/test-create.sh`, `tests/cli/test-resize.sh`, `tests/synthetic.rs`, `tests/cli/test-set.sh` |
| Setting mutable metadata (`virtual_size`, `PhysicalSectorSize`) | Supported | Unreleased (#205) | | `tests/synthetic.rs`, `tests/cli/test-set.sh` |

## Interfaces

remove: `img.vhdx` `create`, `resize`, `set`

| `img.vhdx` `create` | Supported | Unreleased (#201) | | `tests/cli/test-create.sh`, `tests/cli/test-docs.sh` |
| `img.vhdx` `resize` | Supported | Unreleased (#204) | | `tests/cli/test-resize.sh`, `qemu_validation.rs` |
| `img.vhdx` `set` | Supported | Unreleased (#205) | | `tests/cli/test-set.sh` |
