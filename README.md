# ferribak

`ferribak` backs up GitHub repositories to a local or external disk as Git mirrors, verified `.bundle` snapshots, or both. It is designed for unattended nightly runs.

It backs up Git data only: not issues, pull request discussions, releases, wikis or Git LFS objects.

## Install

`ferribak` runs `git`. The Nix package brings its own; every other method needs `git` in `PATH`.

### Linux, WSL2 and Raspberry Pi 5 (Nix flakes)

```sh
nix profile add github:algono/ferribak
nix profile upgrade ferribak              # update later
```

`x86_64-linux` and `aarch64-linux` (Raspberry Pi 5) install the static release binary, once a release has been published. Until then, and on other systems, Nix builds from source, as does `github:algono/ferribak#source`.

### Windows (Scoop)

Available once `ferribak.json` has been added to the [`algono` bucket](https://github.com/algono/scoop-algono):

```powershell
scoop install git                         # if you do not have Git already
scoop bucket add algono https://github.com/algono/scoop-algono
scoop install algono/ferribak
```

### Release archives

[GitHub Releases](https://github.com/algono/ferribak/releases) has archives for Windows (`x86_64`) and Linux (static, `x86_64` and `aarch64`, which covers the Raspberry Pi 5 with a 64-bit OS). Put the `ferribak` executable in a directory in your `PATH`.

### From source (Cargo)

Needs Rust 1.89 or later and a C compiler (on Raspberry Pi OS: `sudo apt install build-essential`).

```sh
cargo install --locked --git https://github.com/algono/ferribak
cargo install --locked --path .           # or from a local clone
```

## Quickstart

These commands are for Linux, with the backup disk mounted at `/mnt/backup`.

1. Create the configuration directory, and the directory that will hold the backups:

   ```sh
   dir="$(dirname "$(ferribak config)")"   # usually ~/.config/ferribak
   mkdir -p "$dir"
   sudo mkdir -p /mnt/backup/github
   sudo chown "$USER" /mnt/backup/github
   ```

2. Create a [fine-grained token](https://github.com/settings/personal-access-tokens/new) with read-only **Contents** and **Metadata** access to the repositories to back up, and save it in a file only you can read:

   ```sh
   touch "$dir/token"
   chmod 600 "$dir/token"
   nano "$dir/token"                       # paste the token
   ```

3. Create `config.toml` at the path printed by `ferribak config`. Use absolute paths (`~` is not expanded):

   ```toml
   [github]
   repos = ["me/project"]                  # example: replace with your OWNER/NAME
   token_file = "/home/me/.config/ferribak/token"

   [destination]
   path = "/mnt/backup/github"
   ```

   Repositories in `repos` are always selected, whatever the discovery filters say. To select repositories automatically, set `enabled = true` under `[github.discovery]` (see [Configuration](#configuration)); `repos = []` is then fine.

4. Check the selection, then back up:

   ```sh
   ferribak list                           # selected repositories; writes nothing
   ferribak init                           # once, with the disk mounted
   ferribak run --repo me/project          # try a single repository
   ferribak run                            # back up everything selected
   ferribak verify
   ```

   `--repo` only narrows the selection: it cannot add a repository that `list` does not show.

## Usage

```sh
ferribak config           # print the configuration path
ferribak init             # mark the destination (once, with the disk mounted)
ferribak list             # show which repositories are selected
ferribak run              # back up
ferribak run --repo me/project
ferribak verify           # re-check everything stored, offline
```

`--config PATH` and `--debug` work with every command; `list`, `run` and `verify` accept `--json`. Reports go to stdout and everything else to stderr.

To troubleshoot, add `--debug`: it prints the paths, backup mode and token source (never the token), API requests, `git` commands and their failure statuses, disk wait retries and snapshot decisions.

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

Complete the [Quickstart](#quickstart) first, then create both unit files by hand (for example with `sudo nano`). Replace `me` with your user, and the `ExecStart` path with the output of `command -v ferribak`.

`/etc/systemd/system/ferribak.service`:

```ini
[Unit]
Description=Back up GitHub repositories
Wants=network-online.target
After=network-online.target

[Service]
Type=oneshot
User=me
ExecStart=/home/me/.nix-profile/bin/ferribak run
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

The Nix package already finds its own `git`. If you installed `ferribak` another way and `git` comes from Nix rather than `/usr/bin/git`, add `Environment="PATH=/home/me/.nix-profile/bin:/usr/bin:/bin"` under `[Service]`.

Enable the timer:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now ferribak.timer
```

Test the service now, without waiting for the timer:

```sh
sudo systemctl start ferribak.service; journalctl -u ferribak.service -n 50 --no-pager
```

`run` contacts GitHub before touching the disk if discovery or a token is configured, so an API failure does not spin it up. Temporary files stay on the destination disk. Besides the backups already stored, leave free space for about three times the size of the largest repository with `mode = "bundle"` (temporary clone, new bundle and verification copy), or twice with `both` (new bundle and verification copy, plus the mirror itself on the first run). `ferribak verify` needs about one. `init` places a marker on the disk, so an unmounted disk causes an error instead of filling the SD card.

## Development

See [docs/DESIGN.md](docs/DESIGN.md).

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

### Releasing

#### Interactive (one step)

**Bash / Zsh (Linux, WSL, macOS):**

```bash
bash -euo pipefail <<'EOF'
[ "$(git branch --show-current)" = "main" ] || { echo "Switch to main first." >&2; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo "Working tree is not clean." >&2; exit 1; }
git pull --ff-only origin main

printf 'Version (X.Y.Z): '
read -r v </dev/tty
[[ "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Invalid version: $v" >&2; exit 1; }
[ -z "$(git tag -l "v$v")" ] || { echo "Tag v$v already exists locally." >&2; exit 1; }

printf 'Release v%s on main? [y/N]: ' "$v"
read -r ok </dev/tty
[[ "$ok" =~ ^[yY]$ ]] || { echo "Aborted."; exit 1; }

tmp="$(mktemp ./Cargo.toml.XXXXXX)"
trap 'rm -f "$tmp"' EXIT
awk -v v="$v" '
  /^\[/ { in_pkg = ($0 ~ /^\[package\][[:space:]]*$/) }
  in_pkg && !done && /^version[[:space:]]*=/ { $0 = "version = \"" v "\""; done = 1 }
  { print }
  END { if (!done) exit 1 }
' Cargo.toml >"$tmp"
cat "$tmp" > Cargo.toml
rm -f "$tmp"

if git diff --quiet Cargo.toml; then
  echo "Cargo.toml is already at version $v." >&2
  exit 1
fi

cargo check
git add Cargo.toml Cargo.lock
git commit -m "chore(release): bump version to $v"
git push origin main
git tag "v$v"
git push origin "v$v"
EOF
```

**PowerShell (`pwsh`):**

```powershell
& {
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $false
    if ((git branch --show-current) -ne 'main') { throw 'Switch to main first.' }
    if (git status --porcelain) { throw 'Working tree is not clean.' }
    git pull --ff-only origin main
    if ($LASTEXITCODE -ne 0) { throw 'git pull failed.' }

    $v = (Read-Host 'Version (X.Y.Z)').Trim()
    if ($v -notmatch '^\d+\.\d+\.\d+$') { throw "Invalid version: $v (expected X.Y.Z)" }
    if (git tag -l "v$v") { throw "Tag v$v already exists locally." }

    $ok = Read-Host "Release v$v on main? [y/N]"
    if ($ok -notmatch '^[yY]$') { Write-Host 'Aborted.'; return }

    $cargoToml = (Resolve-Path 'Cargo.toml').ProviderPath
    $toml = [System.IO.File]::ReadAllText($cargoToml)
    $rx = [regex]'(?m)(^\[package\][ \t]*\r?\n(?:^(?!\[).*\r?\n)*?^version[ \t]*=[ \t]*")[^"]+(")'
    if (-not $rx.IsMatch($toml)) { throw 'Could not find [package] version in Cargo.toml.' }
    $updated = $rx.Replace($toml, "`${1}$v`${2}", 1)
    if ($updated -eq $toml) { throw "Cargo.toml is already at version $v." }
    [System.IO.File]::WriteAllText($cargoToml, $updated, [System.Text.UTF8Encoding]::new($false))

    cargo check
    if ($LASTEXITCODE -ne 0) { throw 'cargo check failed.' }
    git add Cargo.toml Cargo.lock
    if ($LASTEXITCODE -ne 0) { throw 'git add failed.' }
    git commit -m "chore(release): bump version to $v"
    if ($LASTEXITCODE -ne 0) { throw 'git commit failed.' }
    git push origin main
    if ($LASTEXITCODE -ne 0) { throw 'git push main failed.' }
    git tag "v$v"
    if ($LASTEXITCODE -ne 0) { throw 'git tag failed.' }
    git push origin "v$v"
    if ($LASTEXITCODE -ne 0) { throw 'git push tag failed.' }
}
```

#### Manual

1. Bump `version` in `Cargo.toml`, sync `Cargo.lock` with `cargo check`, commit both and push to `main`.
2. Push a matching tag: `git tag vX.Y.Z && git push origin vX.Y.Z`.

The release workflow publishes the Windows ZIP and the static `x86_64` and `aarch64` Linux tarballs with their `.sha256` files, then commits the new version and both Linux hashes of `flake.nix` to `main` (pull afterwards).

### Updating the Scoop bucket

Once the release workflow has finished, copy `ferribak.json` to `bucket/ferribak.json` in [scoop-algono](https://github.com/algono/scoop-algono) (first time only) and run its Excavate workflow, which fills in `version`, `url` and `hash`.

## License

MIT or Apache-2.0, at your option.
