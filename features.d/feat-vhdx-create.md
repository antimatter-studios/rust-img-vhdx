## Writing

remove: Creating or resizing an image

| Creating a new, empty dynamic image | Supported | Unreleased (#201) | | `tests/cli/test-create.sh`, `qemu_validation.rs`, `synthetic.rs` |
| Creating an image above the 64 TiB maximum | Refused, and no file left behind | Unreleased (#203) | | `tests/cli/test-create.sh`, `synthetic.rs` |
| Resizing an image | Not supported | | | `tests/cli/test-unsupported.sh` |

## Interfaces

remove: `img.vhdx` `create`, `resize`, `set`

| `img.vhdx` `create` | Supported | Unreleased (#201) | | `tests/cli/test-create.sh`, `tests/cli/test-docs.sh` |
| `img.vhdx` `resize`, `set` | Not supported (`not implemented`, exit 3) | 0.5.0 | | `tests/cli/test-unsupported.sh` |
