# Design

## Modules

| Module | Responsibility |
| :--- | :--- |
| `cli`, `main` | Arguments, exit codes, stdout reports |
| `config` | TOML schema, validation, token loading |
| `log` | stderr output, `Secret`, redaction |
| `provider` | `Provider` trait; `github` implements it |
| `destination` | `Destination` and `StagedObject` traits; `local` implements them |
| `git` | Runs the system `git`; askpass helper |
| `snapshot` | Bundle creation, verification, rotation |
| `engine` | Per-repository workflow |

## Trait boundaries

- **`Provider`**: `host_key`, `discover`, `remote`. A new Git host lists its repositories and returns a clean URL plus optional credentials limited to one origin.
- **`Destination`**: `capabilities`, `local_root`, `stage`, `open`, `list`, `delete`. Keys are portable relative names, not paths.
- **`StagedObject`**: a `Write` that is finished, read back for verification, then promoted. SFTP and SMB can map this to a temporary name plus rename, OneDrive to an upload session plus move.
- Live mirrors need a file system Git can use, so they require `local_root()`. Destinations without one support `mode = "bundle"` only.

Remote destinations will also need a local scratch directory setting, and locking and `init` moved behind the trait. Both are currently specific to `local`.

## Storage layout

```text
<destination>/
  .ferribak/{layout,lock,tmp/}
  mirrors/<host>/<owner>/<name>.git
  bundles/<host>/<owner>/<name>/<UTC timestamp>.{bundle,json}
```

The manifest (`.json`) is published after its bundle passes verification. Rotation only counts snapshots with a manifest, and runs only after a new one is stored.

## Credentials

Git gets the token through `GIT_ASKPASS`, which points back to this executable. The token lives in the environment of that Git process tree, never in arguments, URLs or Git configuration. The helper answers only for the configured origin, and configured credential helpers are disabled so that none stores the token. Processes of the same user, and root, can still read a process's environment.

## Left out as over-engineering

- **Async runtime and parallel transfers**: one HDD is the bottleneck, and parallel writes make it seek.
- **Workspace with several crates, plugin system, `libgit2`**: one binary and the system `git` are enough.
- **Built-in scheduler**: systemd timers and Task Scheduler already do this.
- **Retry policies, grandfather-father-son retention, notifications**: `keep_last` and exit codes cover the MVP.
- **More capability flags**: only the two that the code reads exist. Add others with the backend that needs them.
