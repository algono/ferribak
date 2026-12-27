# ferribak

`ferribak` backs up GitHub repositories to a local or external disk as Git mirrors, verified `.bundle` snapshots, or both. It is designed for unattended nightly runs.

It backs up Git data only: not issues, pull request discussions, releases, wikis or Git LFS objects.

## Usage

Requires `git` in `PATH`. Building from source needs Rust 1.89 or later and a C compiler (on Raspberry Pi OS: `sudo apt install build-essential`).

```sh
ferribak config           # print the configuration path
ferribak init             # mark the destination (once, with the disk mounted)
ferribak list             # show which repositories are selected
ferribak run              # back up
ferribak run --repo me/project
ferribak verify           # re-check everything stored, offline
```

`--config PATH` and `--debug` work with every command; `list`, `run` and `verify` accept `--json`. Reports go to stdout and everything else to stderr.

| Exit code | Meaning |
| :--- | :--- |
| `0` | Success |
| `1` | Some repositories or stored items failed |
| `2` | Fatal, configuration, authentication or lock error |

## Configuration

```toml
[github]
repos = ["me/project"]                    # always included
token_file = "/home/me/.config/ferribak/token"

[github.discovery]
enabled = true                            # default: false
affiliation = ["owner"]                   # also: collaborator, organization_member
visibility = "all"                        # all, public, private
forks = false
archived = true
include = ["*"]                           # matched against OWNER/NAME
exclude = ["me/scratch-*"]

[backup]
mode = "both"                             # mirror, bundle, both
keep_last = 7                             # snapshots per repository; 0 keeps all

[destination]
path = "/mnt/backup/github"
wait_secs = 30                            # time for the disk to mount
```

On Windows, write paths as `'D:\Backups'` or `"D:/Backups"`.

The token comes from `FERRIBAK_GITHUB_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN` or `token_file`, in that order. It is optional for public repositories in `repos`. A fine-grained token needs read-only **Contents** and **Metadata** access. There is no token flag, because arguments are visible to other users.

New snapshots are only created when a ref (branch, tag or pull request) or the default branch changes. Mirrors follow the remote, including deletions and force-pushes; older bundles are what protect against those. If a remote loses all its refs, the existing backup is kept and the repository is reported as failed.

## Restoring

```sh
git clone /mnt/backup/github/bundles/github.com/me/project/20261227T020000000Z.bundle project
```

To restore every ref to a new empty repository, run `git push --mirror <url>` from the mirror. GitHub rejects the read-only `refs/pull/*`; the other refs are still pushed.

## Nightly runs on a Raspberry Pi

`/etc/systemd/system/ferribak.service`:

```ini
[Unit]
Description=Back up GitHub repositories
Wants=network-online.target
After=network-online.target

[Service]
Type=oneshot
User=me
ExecStart=/usr/local/bin/ferribak run
```

`/etc/systemd/system/ferribak.timer`:

```ini
[Unit]
Description=Nightly GitHub backup

[Timer]
OnCalendar=*-*-* 03:00:00
Persistent=true

[Install]
WantedBy=timers.target
```

Enable it with `sudo systemctl enable --now ferribak.timer`.

`run` contacts GitHub before touching the disk if discovery or a token is configured, so an API failure does not spin it up. Temporary files stay on the destination disk. Besides the backups already stored, leave free space for about three times the size of the largest repository with `mode = "bundle"` (temporary clone, new bundle and verification copy), or twice with `both` (new bundle and verification copy, plus the mirror itself on the first run). `ferribak verify` needs about one. `init` places a marker on the disk, so an unmounted disk causes an error instead of filling the SD card.

## Development

See [docs/DESIGN.md](docs/DESIGN.md).

```sh
cargo fmt --check
cargo clippy --all-targets
cargo test
```

## License

MIT or Apache-2.0, at your option.
