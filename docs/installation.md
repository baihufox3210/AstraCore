# Installation

AstraCore is verified only on an ASUS ROG STRIX B850-A GAMING WIFI7 S NEO. On other boards
fan and lighting support is unverified: check what `astra` detects before writing to the
hardware.

Every installation method below installs `astra`, `astrad` and `astra-helper`, the
`astrad.service` unit, the `astracore` group (sysusers), and loads `i2c-dev` and `nct6775`
at boot. See [service.md](service.md) for what the service does once it runs.

## Arch Linux

```bash
paru -S astracore                          # the latest release; first point paru here (below)
cd packaging/arch && makepkg -si           # or: this working tree, as astracore-local
```

Both packages install the same files and start astrad; installing one replaces the other.
Packages built from this tree, and releases after 0.1.0, also install shell completions
(bash, zsh, fish) and a man page for every subcommand (`man astra-fans-set`).

### Pointing paru at this repository

AstraCore is not on the AUR yet, so paru is pointed at this repository once. With paru
installed (`yay -S paru-bin` if not):

```bash
printf '\n[astracore]\nUrl = https://github.com/baihufox3210/AstraCore\nDepth = 3\n' | sudo tee -a /etc/paru.conf
paru -Sy --pkgbuilds && paru -S astracore
```

This lists the repository in `/etc/paru.conf` as a PKGBUILD repository; `Depth = 3` is
needed because paru looks only two levels deep by default and the package is in
`packaging/aur`. From then on `paru -Syu` updates AstraCore with everything else. Note that
`paru -Sya` does not refresh PKGBUILD repositories (`-a` means AUR only).

Without paru, one command builds and installs the latest release, but it is not updated
automatically (to update, run `git pull && makepkg -si` in that folder):

```bash
git clone https://github.com/baihufox3210/AstraCore && cd AstraCore/packaging/aur && makepkg -si
```

Once AstraCore is on the AUR, `paru -S astracore` alone is enough; the files in
`packaging/aur` can go there as they are. Both packages (`astracore` and `astracore-local`)
install the same files and start astrad; installing one replaces the other.

## Other distributions

### From source with astra-helper

Needs Rust 1.88 or newer and systemd.

```bash
cargo build --release --workspace
sudo ./target/release/astra-helper install --execute     # into /usr/local/bin
```

Without `--execute` the helper only lists what it would do. It copies the binaries, writes
the unit, the module list and the sysusers file under `/etc`, creates the group, loads the
modules and enables the service. `astra-helper uninstall --execute` reverses it, keeping the
state in `/var/lib/astracore` and the group (`sudo groupdel astracore`).

Completions are not installed this way; generate them with `astra completions <shell>`,
for example:

```bash
astra completions zsh > ~/.local/share/zsh/site-functions/_astra
astra completions bash > ~/.local/share/bash-completion/completions/astra
astra completions fish > ~/.config/fish/completions/astra.fish
```

### Building a distribution package

`packaging/install-files.sh` stages every file of a package under a destination root, the
same way for any distribution; the Arch packages use it too:

```bash
cargo build --release --workspace
PREFIX=/usr PKGNAME=astracore packaging/install-files.sh "$DESTDIR"
```

It installs the binaries, the systemd unit (with `ExecStart` pointing into `$PREFIX/bin`),
sysusers and modules-load files, completions, man pages, license and documentation. The
package must then, on installation, run `systemd-sysusers astracore.conf`, load the modules
(`modprobe -a i2c-dev nct6775`) and enable `astrad.service`; on removal, disable it. See
`packaging/aur/astracore.install` for the scriptlets the Arch package uses.

## First use

Read-only commands (`astra info`, `astra sensors`, `astra devices`) work immediately
after installation. If you are upgrading from `asusio`, `astrad` carries over
`/var/lib/asusio/state.json` on first start and `astra` copies
`~/.config/asusio/lighting.json` the first time it needs it.

On a new machine, managed lighting commands (`astra lighting set`, `sync`, `mode`,
`source`, `status`, `targets`, `calibrate`) require a host-local manifest at
`~/.config/astracore/lighting.json` (or `$XDG_CONFIG_HOME/astracore/lighting.json`):

```bash
astra lighting list                         # inspect USB/HID interfaces (also: i2c-list)
astra lighting setup --from /path/to/local-manifest.json # validate, bind to this host and install
astra lighting set all 80C0FF --execute     # as your user; restored at every boot
```

Prepare a schema-1 JSON manifest with `targets` and no `host_fingerprint` as described
in [lighting.md](lighting.md). Use `astra lighting --config <path> ...` if the manifest
lives elsewhere (required under `sudo`), and `--socket <path>` to target a non-default
`astrad` socket without falling back to direct writes.

## Releasing

The release procedure is at the top of [CHANGELOG.md](../CHANGELOG.md).
