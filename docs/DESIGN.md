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
| `changes` | Differences between two ref states |
| `history` | Run records |
| `shutdown` | Signal flag and interruptible waiting |

## Trait boundaries

- **`Provider`**: `host_key`, `discover`, `remote`. A new Git host lists its repositories and returns a clean URL plus optional credentials limited to one origin.
- **`Destination`**: `capabilities`, `local_root`, `stage`, `open`, `list`, `delete`. Keys are relative names, not paths. Windows-reserved names such as `aux` are rejected only when running on Windows, so a disk written elsewhere may hold files that Windows cannot open.
- **`StagedObject`**: a `Write` that is finished, read back for verification, then promoted. SFTP and SMB can map this to a temporary name plus rename, OneDrive to an upload session plus move.
- Live mirrors need a file system Git can use, so they require `local_root()`. Destinations without one support `mode = "bundle"` only.

This contract favours safety over bandwidth and compatibility. Verifying through `reopen` downloads every new bundle in full from a remote destination. Snapshots are refused without `atomic_promote`, which excludes storage that cannot rename atomically (possibly some FTP servers). Revisit both with the first remote backend.

Remote destinations will also need a local scratch directory setting, and locking and `init` moved behind the trait. Both are currently specific to `local`.

## Storage layout

```text
<destination>/
  .ferribak/{layout,lock,tmp/}
  .ferribak/history/<run number>.json
  mirrors/<host>/<owner>/<name>.git
  bundles/<host>/<owner>/<name>/<UTC timestamp>.{bundle,json}
```

The manifest (`.json`) is published after its bundle passes verification. Rotation only counts snapshots with a manifest, and runs only when the latest snapshot is current: after storing a new one, and on later unchanged runs, which finishes a rotation that failed. A lower `keep_last` therefore applies on the next run.

`tmp/` is emptied whenever the lock is taken, which removes whatever an interrupted `run` or `verify` left there.

## History

Snapshot manifests cannot provide the history: `mirror` mode has none, rotation deletes them, and they say nothing about empty or failed repositories. So each run writes its own record, holding the counts and the reports of the repositories that were not unchanged. Ref names are capped per kind and operation, and only the newest 365 records are kept.

A record is staged and promoted like any object, and rewritten after each repository that is not unchanged, so a killed run keeps its progress. Records are numbered rather than dated, so a wrong clock cannot reorder or expire the wrong ones. Failing to write one is only a warning: it must not fail a backup. Being under `.ferribak/`, they are invisible to `verify`, which only reads `mirrors/` and `bundles/`. `history` takes no lock, since it writes nothing and records are replaced atomically.

Changes are computed against the newest manifest, so those of a run that failed to store a snapshot are reported by the next one. `mirror` mode compares the mirror before and after fetching, including after a failed fetch.

## Interruption

On Unix, a signal handler only stores the signal number. `run` and `verify` poll it between steps, so staged objects are dropped and the lock is released by returning normally. Every Git command leads its own session; a watcher thread sends its process group `SIGTERM` (so Git removes its lock files), then `SIGKILL` after 5 seconds. This also stops helpers such as `git-remote-https`, which would otherwise keep the pipes open. The session has no terminal, so nothing Git starts can prompt on it. Discovery runs on a thread that is abandoned on interruption; it never touches the destination. Windows has no handler.

## Credentials

There may be several tokens. `discover` records which one reads each repository, and `remote` hands Git only that one.

Git gets the token through `GIT_ASKPASS`, which points back to this executable. The token lives in the environment of that Git process tree, never in arguments, URLs or Git configuration. The helper answers only for the configured origin, and configured credential helpers are disabled so that none stores the token. `url.*.insteadOf` rules are overridden for authenticated URLs, so they cannot divert a transfer away from the token; other Git settings, such as proxies and CA certificates, still apply. Git's trace variables stay usable because Git redacts `Authorization` headers unless `GIT_TRACE_REDACT` disables it, and that variable is removed. Processes of the same user, and root, can still read a process's environment.

## Left out as over-engineering

- **Async runtime and parallel transfers**: one HDD is the bottleneck, and parallel writes make it seek.
- **Workspace with several crates, plugin system, `libgit2`**: one binary and the system `git` are enough.
- **Built-in scheduler**: systemd timers and Task Scheduler already do this.
- **Retry policies, grandfather-father-son retention, notifications**: `keep_last` and exit codes cover the MVP.
- **More capability flags**: only the two that the code reads exist. Add others with the backend that needs them.
