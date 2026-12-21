## Writing

remove: Creating or resizing an image

| Creating a new, empty dynamic image | Supported | Unreleased (#201) | | `tests/cli/test-create.sh`, `qemu_validation.rs`, `synthetic.rs` |
| Creating an image above the 64 TiB maximum | Refused, and no file left behind | Unreleased (#203) | | `tests/cli/test-create.sh`, `synthetic.rs` |
| Resizing a dynamic image (grow, or shrink when no allocated data is cut off) | Supported | Unreleased (#204) | | `tests/synthetic.rs`, `qemu_validation.rs`, `tests/cli/test-resize.sh` |

## Interfaces

remove: `img.vhdx` `create`, `resize`, `set`

| `img.vhdx` `create` | Supported | Unreleased (#201) | | `tests/cli/test-create.sh`, `tests/cli/test-docs.sh` |
| `img.vhdx` `resize` | Supported | Unreleased (#204) | | `tests/cli/test-resize.sh`, `qemu_validation.rs` |
| `img.vhdx` `set` | Not supported (`not implemented`, exit 3) | 0.5.0 | | `tests/cli/test-unsupported.sh` |
