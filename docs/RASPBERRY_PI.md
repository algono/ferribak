# Backups on an occasionally used Raspberry Pi (RetroPie)

This setup suits a Pi that is switched on now and then, with a USB disk that may be unplugged and may also hold ROMs. A few minutes after boot, `systemd` runs a backup if the last successful one is old enough.

Replace every placeholder:

| Placeholder | Meaning |
| :--- | :--- |
| `<USER>` | The account that runs the backup (the one whose configuration you use) |
| `<UUID>` | The disk's file system UUID, from `lsblk -f` |
| `<MOUNT_PATH>` | Where the disk is mounted; an absolute path without spaces |
| `<BACKUP_DIR>` | The backup directory inside the disk |
| `<CONFIG_PATH>` | The configuration file, as printed by `ferribak config` run as `<USER>`; without spaces |
| `<FERRIBAK_PATH>` | The executable, as printed by `command -v ferribak`; without spaces |

## 1. Check the software

Install `ferribak` as described in the [README](../README.md#install). The release binaries are 64-bit; on a 32-bit OS, build from source (Rust 1.89 or later).

`ferribak` needs Git 2.29 or later, for `fetch --no-write-fetch-head` and `init --object-format`. Older OS images, such as those based on Debian Buster, may have an older one, so check on the Pi:

```sh
git --version
```

Prefer 2.36 or later: `ferribak` asks Git to flush what it writes to disk (`core.fsync=all`), and older versions silently ignore that, which makes the mirrors more vulnerable to power loss.

If yours is too old, upgrade the OS or install `ferribak` with Nix on a 64-bit OS, which brings its own Git.

## 2. Mount the disk

Prefer `ext4`: its journal copes much better with power loss. `exFAT` and `FAT32` work, but are far more likely to be corrupted, `FAT32` limits files to 4 GiB, and neither can protect private repositories with file permissions. **Reformatting erases the disk, including any ROMs**, so copy them elsewhere first.

Add one line to `/etc/fstab` (keep a copy of the file, and remove any other entry for this disk):

```fstab
UUID=<UUID> <MOUNT_PATH> ext4 defaults,noatime,nofail,x-systemd.device-timeout=10s 0 2
```

- `nofail` lets the Pi boot without the disk. Without it, an unplugged disk can leave you in emergency mode.
- `x-systemd.device-timeout=10s` limits how long a missing disk is waited for.
- For `exFAT`, use type `exfat`, end the line with `0 0` and add `uid=<UID>,gid=<GID>,umask=0022` to the options (numbers from `id <USER>`).

If something else also mounts USB disks (RetroPie's USB ROM service or a desktop automounter), make sure this disk ends up at `<MOUNT_PATH>` only. Then mount it and create the backup directory:

```sh
sudo mkdir -p <MOUNT_PATH>
sudo systemctl daemon-reload
sudo mount <MOUNT_PATH>
findmnt <MOUNT_PATH>                        # must show the USB disk
sudo mkdir -p <MOUNT_PATH>/<BACKUP_DIR>
sudo chown <USER> <MOUNT_PATH>/<BACKUP_DIR>   # ext4 only
```

## 3. Configure ferribak

As `<USER>`, create the token file and configuration as in the [Quickstart](../README.md#quickstart), with:

```toml
[destination]
path = "<MOUNT_PATH>/<BACKUP_DIR>"
```

Keep the token in `github.token_file` with mode `600`. Never put it in a unit file: those are readable by every user.

```sh
ferribak --config <CONFIG_PATH> list
ferribak --config <CONFIG_PATH> init        # once, with the disk mounted
ferribak --config <CONFIG_PATH> run         # the first backup can take long
ferribak --config <CONFIG_PATH> verify
```

## 4. Add the interval wrapper

`OnCalendar=daily` with `Persistent=true` can run twice in a row around midnight. This wrapper instead measures the time since the last run that exited with code `0`. A failed or interrupted run leaves the stamp alone, so the next boot tries again.

Save it as `ferribak-periodic`:

```sh
#!/bin/sh
# Usage: ferribak-periodic STAMP HOURS COMMAND [ARG...]
# Runs COMMAND if HOURS have passed since it last succeeded.
if [ "$#" -lt 3 ]; then
    echo "usage: $0 STAMP HOURS COMMAND [ARG...]" >&2
    exit 2
fi
stamp=$1
hours=$2
shift 2

if [ -f "$stamp" ]; then
    age=$(($(date +%s) - $(stat -c %Y "$stamp")))
    # A negative age means the clock was wrong at one of the two times.
    if [ "$age" -ge 0 ] && [ "$age" -lt $((hours * 3600)) ]; then
        echo "Last successful backup was $((age / 3600)) h ago; not due yet."
        exit 0
    fi
fi

# Wait for the command to clean up on shutdown, and report its exit code.
trap : HUP INT TERM
"$@" || exit
touch "$stamp"
```

```sh
sudo install -m 755 ferribak-periodic /usr/local/bin/ferribak-periodic
```

## 5. Create the units

These replace the units of the README's [nightly setup](../README.md#nightly-runs-on-a-raspberry-pi), if you created them.

`/etc/systemd/system/ferribak.service`:

```ini
[Unit]
Description=Back up GitHub repositories
Wants=network-online.target
After=network-online.target time-sync.target
RequiresMountsFor=<MOUNT_PATH>
ConditionPathIsMountPoint=<MOUNT_PATH>

[Service]
Type=oneshot
User=<USER>
StateDirectory=ferribak
ExecStart=/usr/local/bin/ferribak-periodic /var/lib/ferribak/last-success 24 <FERRIBAK_PATH> --config <CONFIG_PATH> run
Nice=19
IOSchedulingClass=idle
TimeoutStopSec=30s
```

`/etc/systemd/system/ferribak.timer`:

```ini
[Unit]
Description=Back up GitHub repositories after boot

[Timer]
OnBootSec=2min
# Uncomment if the Pi sometimes stays on for days.
#OnCalendar=hourly

[Install]
WantedBy=timers.target
```

- **Interval:** `24` is in hours; use `48` or `72` for every two or three days. If you play at about the same time each day, `20` avoids skipping a day by a few minutes.
- **Gaming:** `OnBootSec` lets EmulationStation load first; raise it if needed. `Nice=19` and `IOSchedulingClass=idle` yield to games, although how strictly disk priority is honoured depends on the kernel's I/O scheduler, and the network is not limited.
- **Disk missing:** the service does not run `ferribak`. With `RequiresMountsFor=`, the journal usually shows a failed mount dependency rather than a skipped condition. The next boot tries again.
- **`x-systemd.automount`:** not recommended here. The automount point itself satisfies `ConditionPathIsMountPoint=`, even with no disk behind it. `ferribak` still refuses to write without the marker that `init` created.
- **Git from Nix:** if you did not install `ferribak` with Nix but `git` comes from it, add `Environment="PATH=/home/<USER>/.nix-profile/bin:/usr/bin:/bin"` under `[Service]`.

### Network and clock

A Pi without a clock battery starts with a stale time. `After=time-sync.target` only waits for a real synchronisation if a waiting service is enabled; with `systemd-timesyncd`:

```sh
timedatectl status
sudo systemctl enable systemd-time-wait-sync.service
```

Likewise, `network-online.target` only waits if your network service provides a "wait online" step. On images using `dhcpcd`, enable waiting for the network at boot in `raspi-config`. Offline, the backup either waits or fails, and the stamp stays unchanged.

### Enable and test

```sh
sudo systemctl daemon-reload
sudo systemd-analyze verify /etc/systemd/system/ferribak.service /etc/systemd/system/ferribak.timer
sudo systemctl enable ferribak.timer
sudo systemctl start ferribak.service
journalctl -u ferribak.service -n 50 --no-pager
```

`start` also honours the interval. To force a run: `sudo rm /var/lib/ferribak/last-success`.

## Shutting down and power loss

Shut down from EmulationStation's menu or with `sudo poweroff`. On `SIGTERM`, `ferribak` starts no further repository, stops Git (killing it after 5 seconds if necessary), releases the lock and exits with code `2`. `TimeoutStopSec=30s` leaves room for that; a disk that hangs can still exceed it and be killed.

**Pulling the plug is different.** `ferribak` publishes a snapshot only after flushing and verifying it, but no software can guarantee that a USB disk or bridge has really written its cache. `ext4` and clean shutdowns lower the risk; they do not remove it.

## Recovery and troubleshooting

- **Temporary files** (including `staged-*.partial`) in `.ferribak/tmp` are removed automatically by the next `run` or `verify`, once it holds the lock.
- **After a hard power cut**, run `ferribak --config <CONFIG_PATH> verify`. If the file system itself is damaged, unmount the disk and check it with `fsck` first.
- **Bundles without a manifest** are reported by `verify` as `No manifest: left by an interrupted run and safe to delete`. Delete the listed `.bundle` yourself; `ferribak` never does.
- **Stale Git files** in a mirror can make later runs fail (for example `Unable to create '….lock': File exists`). Make sure nothing is using the disk, then list them:

  ```sh
  sudo systemctl stop ferribak.timer ferribak.service
  pgrep -a '^(\.?ferribak|fbk$|git($|-))'     # must print nothing
  find <MOUNT_PATH>/<BACKUP_DIR>/mirrors \( -name '*.lock' -o -name 'tmp_pack_*' -o -name '.tmp-*' \) -print
  ```

  Review the list, delete those files, run `verify`, then `sudo systemctl start ferribak.timer`. Leave `.ferribak/lock` alone: the system releases that lock by itself.
- **A backup on every boot:** only a fully successful run updates the stamp, so one repository that keeps failing (for example one whose remote was emptied) keeps the backup due. Fix it or remove it from the selection.
- **What did the last runs do?** `ferribak --config <CONFIG_PATH> history` lists what changed or failed, without network access.
- **Nothing happens:** check `systemctl list-timers ferribak.timer` and the journal. For more detail, run `ferribak --config <CONFIG_PATH> --debug run` as `<USER>`.
