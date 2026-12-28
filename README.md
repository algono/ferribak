# ferribak

`ferribak` backs up GitHub repositories to a local or external disk as Git mirrors, verified `.bundle` snapshots, or both. It is designed for unattended nightly runs.

It backs up Git data only: not issues, pull request discussions, releases, wikis or Git LFS objects.

## Install

`ferribak` runs `git`. The Nix package brings its own; every other method needs `git` in `PATH`.

`fbk` is a short alias for interactive use, with the same commands and options. Keep using `ferribak` in scripts and `systemd` units.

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

[GitHub Releases](https://github.com/algono/ferribak/releases) has archives for Windows (`x86_64`) and Linux (static, `x86_64` and `aarch64`, which covers the Raspberry Pi 5 with a 64-bit OS). Put the `ferribak` executable in a directory in your `PATH`, along with `fbk` if you want the alias (archives of releases after 0.1.2 include it).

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
ferribak history          # what recent runs changed, offline
```

`--config PATH` and `--debug` work with every command; `list`, `run`, `verify` and `history` accept `--json`. Reports go to stdout and everything else to stderr.

To troubleshoot, add `--debug`: it prints the paths, backup mode and token sources (never the tokens), API requests, `git` commands and their failure statuses, disk wait retries and snapshot decisions.

| Exit code | Meaning |
| :--- | :--- |
| `0` | Success |
| `1` | Some repositories, stored items or history records failed |
| `2` | Fatal, configuration, authentication or lock error, or interrupted |

On Linux, `SIGINT` (Ctrl-C), `SIGTERM`, `SIGHUP` and `SIGQUIT` stop `run` and `verify` cleanly: no further repository is started, Git is stopped, and the exit code is `2`. With `--json`, the report has `"status": "interrupted"`; for a `run` cut short while backing up, `repos` lists only the repositories it finished. Snapshots already stored are kept. Ctrl-C on Windows is not handled.

## What changed

`run` follows each repository on stderr with its outcome: `updated`, `unchanged`, `empty` or `failed`. The summary on stdout lists all but the unchanged ones:

```text
4 repositories: 2 updated, 1 unchanged, 0 empty, 1 failed; 2 snapshots added, 0 rotated out
new: me/fresh
updated: me/project (default branch main -> dev; branches: +dev ~main -old; tags: +v2)
failed: me/gone
```

`+`, `~` and `-` mean added, updated (including force-pushes) and deleted. Text shows up to five names for each. Changes are relative to the latest snapshot, or to the mirror with `mode = "mirror"`. A repository without either is listed under `new`.

With `--json`, each entry of `repos` that differs has a `changes` object. A new repository has `new_repository`, with the number of `branches`, `tags`, `pull_requests` and `other_refs`. Otherwise it has any of `default_branch` (`from`, `to`) and `branches`, `tags`, `pull_requests` and `other_refs`, each with `added`, `updated` and `deleted` (`count`, and up to 50 `names`). A failed repository can have `changes` too, and the `snapshot` it stored before failing.

### History

```sh
ferribak history                          # the last 10 runs, newest first
ferribak history --limit 0                # every run kept
ferribak history --repo me/project        # repeatable
```

`history` reads the destination only: it needs neither network, token nor Git, and works while a backup is running. Each `run` that reaches the destination is recorded, and the latest 365 records are kept. With `--repo`, only runs where that repository was not unchanged are shown and counted by `--limit`; the totals still describe the whole run. Times are UTC by the machine's clock, which may be wrong on a Pi without a clock battery; run numbers always give the order.

Runs made before this feature are not listed. A repository that was interrupted is not recorded; with `mode = "mirror"`, refs it had already fetched do not show up later either.

With `--json`, `runs` lists `run`, `started_ms`, `complete` (every selected repository was processed), `selected`, `counts` and `repos`, whose entries are those of `run --json`. Records are read from the newest until `--limit` runs are found, so older ones are not checked; `--limit 0` reads them all. An unreadable record that is read is reported on stderr, does not count towards `--limit` and makes the exit code `1`.

## Configuration

```toml
[github]
repos = ["me/project"]                    # always included
token_file = "/home/me/.config/ferribak/token"
token_files = ["/home/me/.config/ferribak/token-org"]  # optional, more tokens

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

### Snippet to paste a token to a file without leaving it in the shell history:

```bash
token_file=~/.config/ferribak/token-org
install -d -m 700 ~/.config/ferribak
(umask 077 && read -rs -p "GitHub token: " token && printf '%s\n' "$token" > "$token_file")
unset token

# Verify permissions (600) and line endings (single trailing newline, no CR/extra blank lines)
stat -c '%a %n' "$token_file"
wc -l "$token_file"
LC_ALL=C tr -d '\015' < "$token_file" | cmp -s - "$token_file" && echo "no CR"
unset token_file
```

### Several tokens and organizations

A fine-grained token covers one owner (you or one organization). To back up several, create one token per owner, save each in its own file (`chmod 600`) and list the files in `token_files`. They are used in addition to the token above, which comes first; a repeated token is used once.

Discovery lists repositories with every token and merges the results. The default `affiliation` is only `owner`, so add `organization_member` to include organization repositories:

```toml
[github.discovery]
enabled = true
affiliation = ["owner", "organization_member"]
```

Each repository is read with the first token that lists it. For one in `repos` that no token lists, the first token that can see it is used. Give every token **Contents** access to what it can see, or an earlier token may be chosen and fail to fetch. A rejected or unreadable token stops the whole run.

New snapshots are only created when a ref (branch, tag or pull request) or the default branch changes. Mirrors follow the remote, including deletions and force-pushes; older bundles are what protect against those. If a remote loses all its refs, the existing backup is kept and the repository is reported as failed.

## Restoring

```sh
git clone /mnt/backup/github/bundles/github.com/me/project/20261227T020000000Z.bundle project
```

To restore every ref to a new empty repository, run `git push --mirror <url>` from the mirror. GitHub rejects the read-only `refs/pull/*`; the other refs are still pushed.

## Nightly runs on a Raspberry Pi

For a Pi that is only switched on now and then (for example with RetroPie), follow [docs/RASPBERRY_PI.md](docs/RASPBERRY_PI.md) instead.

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

cur="$(awk '
  /^\[/ { in_pkg = ($0 ~ /^\[package\][[:space:]]*$/) }
  in_pkg && /^version[[:space:]]*=[[:space:]]*"[^"]+"/ {
    line = $0
    sub(/^version[[:space:]]*=[[:space:]]*"/, "", line)
    sub(/".*$/, "", line)
    print line
    found = 1
    exit
  }
  in_pkg && raw == "" && /^version([[:space:]]*=|\.)/ {
    raw = $0
    sub(/\r$/, "", raw)
  }
  END {
    if (!found) {
      if (raw != "") print "Unsupported version line: " raw > "/dev/stderr"
      exit 1
    }
  }
' Cargo.toml)" || { echo "Could not read [package] version from Cargo.toml." >&2; exit 1; }

if [[ "$cur" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  next="${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.$((10#${BASH_REMATCH[3]} + 1))"
  printf 'Version (current: %s, leave empty for %s): ' "$cur" "$next"
else
  next=""
  printf 'Could not deduce next version from "%s".\n' "$cur" >&2
  printf 'Version (current: %s, enter X.Y.Z): ' "$cur"
fi
read -r v </dev/tty
v="${v#"${v%%[![:space:]]*}"}"
v="${v%"${v##*[![:space:]]}"}"
v="${v:-$next}"
[ -n "$v" ] || { echo "No version entered." >&2; exit 1; }
[[ "$v" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Invalid version: $v (expected X.Y.Z)" >&2; exit 1; }
[ "$v" != "$cur" ] || { echo "Cargo.toml is already at version $v." >&2; exit 1; }
[ -z "$(git tag -l "v$v")" ] || { echo "Tag v$v already exists locally." >&2; exit 1; }

printf 'Release v%s (from %s) on main? [y/N]: ' "$v" "$cur"
read -r ok </dev/tty
[[ "$ok" =~ ^[yY]$ ]] || { echo "Aborted."; exit 1; }

tmp="$(mktemp ./Cargo.toml.XXXXXX)"
trap 'rm -f "$tmp"' EXIT
awk -v v="$v" '
  /^\[/ { in_pkg = ($0 ~ /^\[package\][[:space:]]*$/) }
  in_pkg && !done && /^version[[:space:]]*=[[:space:]]*"[^"]+"/ {
    sub(/"[^"]*"/, "\"" v "\"")
    done = 1
  }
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

    $cargoToml = (Resolve-Path 'Cargo.toml').ProviderPath
    $toml = [System.IO.File]::ReadAllText($cargoToml)
    $rx = [regex]'(?m)(^\[package\][ \t]*\r?\n(?:^(?!\[).*\r?\n)*?^version[ \t]*=[ \t]*")([^"]+)(")'
    $m = $rx.Match($toml)
    if (-not $m.Success) {
        $rawRx = [regex]'(?m)^\[package\][ \t]*\r?\n(?:^(?!\[).*\r?\n)*?(^version(?:[ \t]*=|\.).*)'
        $rm = $rawRx.Match($toml)
        if ($rm.Success) {
            throw "Unsupported version line in [package]: $($rm.Groups[1].Value.TrimEnd("`r"))"
        }
        throw 'Could not find [package] version in Cargo.toml.'
    }
    $cur = $m.Groups[2].Value
    $next = $null
    if ($cur -match '^(\d+)\.(\d+)\.(\d+)$') {
        $next = '{0}.{1}.{2}' -f [int]$Matches[1], [int]$Matches[2], ([int]$Matches[3] + 1)
        $raw = Read-Host "Version (current: $cur, leave empty for $next)"
    } else {
        Write-Warning "Could not deduce next version from '$cur'."
        $raw = Read-Host "Version (current: $cur, enter X.Y.Z)"
    }
    if ($null -eq $raw) { throw 'Aborted (no input).' }
    $inputVer = $raw.Trim()
    $v = if ([string]::IsNullOrEmpty($inputVer)) { $next } else { $inputVer }
    if ([string]::IsNullOrEmpty($v)) { throw 'No version entered.' }
    if ($v -notmatch '^\d+\.\d+\.\d+$') { throw "Invalid version: $v (expected X.Y.Z)" }
    if ($v -eq $cur) { throw "Cargo.toml is already at version $v." }
    if (git tag -l "v$v") { throw "Tag v$v already exists locally." }

    $ok = Read-Host "Release v$v (from $cur) on main? [y/N]"
    if ($ok -notmatch '^[yY]$') { Write-Host 'Aborted.'; return }

    $updated = $rx.Replace($toml, "`${1}$v`${3}", 1)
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

Excavate does not copy other changes, such as to `bin`: make those in the bucket by hand. Only list an executable there once the release it points to contains it, or installing fails.

## License

MIT or Apache-2.0, at your option.
