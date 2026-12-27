# Offline desktop recovery on Fedora

Run this destructive test only inside disposable GNOME guests. It deliberately
prevents GDM from starting. Keep the hypervisor console open. Do not mount host
directories or use a personal login. Discard each clone after collecting the
results. Never run Assist as root.

## Run a disposable guest with QEMU

On a Linux host with KVM, QEMU, `qemu-img` and `flock`, set `ASSIST_VM_DIR`
to a private directory outside the checkout. Choose a guest size before
installation and keep it for the entire run. Each size has separate disks
and snapshots. Allow extra space for snapshot writes.

| `ASSIST_VM_RAM_GIB` | CPUs | Disk | Coverage |
|---|---:|---:|---|
| `4` | 2 | 40 GiB | Guided recovery and journal authorization on smaller hosts |
| `8` | 4 | 40 GiB | Guided recovery and journal authorization |
| `24` (default) | 8 | 100 GiB | Full suite including model consent and offline CPU inference |

Run one guest at a time. Use a verified Fedora release ISO.
The launcher checks KVM and available memory
before boot. It uses standard VGA and never shares host directories.

```bash
export ASSIST_VM_DIR="$HOME/assist-guests"
export ASSIST_VM_RAM_GIB=8
vm() { bash tests/assist/vm.sh workstation "$@"; }
vm install /path/to/verified-workstation.iso
```

Repeat with `silverblue` and its ISO. If using SSH, supply an existing TAP
interface on the isolated test switch through `ASSIST_TAP` during setup
and SSH runs. The launcher never configures the host network. Omit this
variable for console runs. The setup and first-use boots have internet
access for installation. The ready boots have no internet adapter.

1. Follow the guest setup below. After poweroff, run `vm snapshot first-use`.
2. Use `vm run first-use` for disposable authorization tests. Use `vm setup`
   to boot the persistent working copy and prepare the failure. Run it again
   after a poweroff if setup is incomplete.
3. After injecting the failure and powering off, run `vm snapshot ready`.
4. Run `vm run ready` once per recovery scenario. Reboot inside the guest
   to keep the investigation across boots. Copy evidence out before shutdown.
   The launcher discards the run's overlay when QEMU exits. It refuses to
   replace snapshots. Keep the entire disk chain together.

## Prepare a 4 or 8 GiB guest

Use an x86_64 Workstation or Silverblue release matching the RPM's Fedora
version. Choose an image with a newer kernel or deployment available. Create
an administrator named `tester` and a separate standard user for desktop
checks. Copy this checkout to `~/aileron` in the tester account. Extract
the `assist-recovery-x86_64` artifact from the same revision's CI run in an
empty directory inside the guest. Only use an artifact from a trusted build.
Run these commands there:

```bash
if test -e /run/ostree-booted; then
    sudo rpm-ostree install --allow-inactive ./aileron-assist-*.rpm jq openssh-server
else
    sudo dnf5 install --setopt=install_weak_deps=False ./aileron-assist-*.rpm jq openssh-server
fi
sudo mkdir -p /var/log/journal
sudo systemd-tmpfiles --create --prefix /var/log/journal
sudo journalctl --flush
```

Reboot into the installed system. Verify that `rpm -V aileron-assist`
succeeds and `rpm -q aileron aileron-daemon` reports both absent. For SSH,
use the isolated network setup below. Skip the source build and model setup.
Power off and take the `first-use` snapshot.

### Check protected journal access

Use a disposable `vm run first-use` clone. As `tester`, create two distinct
system journal records:

```bash
sudo systemd-run --wait --unit=assist-selected /usr/bin/echo selected-marker
sudo systemd-run --wait --unit=assist-other /usr/bin/echo unrelated-marker
```

Log in on a text console as the standard user without journal access.
Check that ordinary `journalctl -b -u assist-selected.service` cannot show
the marker. Press Ctrl+C at the terminal password prompt. Check for exit
status 130 and no journal records. If the authentication agent has its own
Cancel action, use it in a separate run and check for status 126.

```bash
boot=$(tr -d '-' </proc/sys/kernel/random/boot_id)
pkexec /usr/libexec/aileron-assist-journal "$boot" unit assist-selected.service
echo "$?"
```

In the same shell, approve the next request through polkit. Require `true`
from jq and exit status 0 from the pipeline.

```bash
set -o pipefail
pkexec /usr/libexec/aileron-assist-journal "$boot" unit assist-selected.service |
    jq -es --arg boot "$boot" '
      any(.[]; .MESSAGE == "selected-marker") and
      all(.[]; ._BOOT_ID == $boot and ._SYSTEMD_UNIT == "assist-selected.service"
               and .MESSAGE != "unrelated-marker")'
```

Record cancellation, policy denial and a missing authentication agent
separately. A policy denial must return 127 without journal records. Shut
down the clone. Start `vm setup` and continue at [Create the failure](#create-the-failure).
Run the guided and inconclusive scenarios. Leave the model consent and CPU
rows unverified until the full suite runs.

## Prepare a 24 GiB guest

Unset `ASSIST_VM_RAM_GIB` before installation. Use the Fedora 44 x86_64
Workstation and Silverblue release ISOs with newer
updates available. Record ISO checksums. Give each guest 8 virtual CPUs with
host CPU features, 24 GiB RAM, 100 GiB disk, standard VGA, no 3D acceleration
or device passthrough, and a temporary internet adapter. Add a second adapter
on a private switch with just a test client, no forwarding, gateway or DHCP.
Use `192.0.2.1/24` on the client. Create a fresh administrator named `tester`
and a separate account for desktop checks. Leave graphical boot enabled.

Copy the checkout under test to `~/aileron` in each guest. Use Bash. Install
the prerequisites while online. Run only the branch for this guest. Check the
proposed transaction before accepting. Keep the original kernel on Workstation.

```bash
packages=(cargo gcc gcc-c++ git meson ninja-build pkgconf-pkg-config gettext
  glib2-devel liburing-devel json-glib-devel fuse3-devel gdk-pixbuf2-devel
  gstreamer1 gstreamer1-plugins-base-devel gstreamer1-plugins-good pipewire-devel
  wireplumber-devel dbus-devel umockdev-devel python3-gobject python3-dbus
  python3-dbusmock python3-pytest bubblewrap crun skopeo jq openssh-server
  gsettings-desktop-schemas polkit)
if test -e /run/ostree-booted; then
    sudo rpm-ostree install --allow-inactive "${packages[@]}"
else
    sudo dnf5 install "${packages[@]}"
fi
sudo mkdir -p /var/log/journal
sudo systemd-tmpfiles --create --prefix /var/log/journal
sudo journalctl --flush
```

### Isolated SSH setup for either guest size

Skip this step for console-only runs. On the private switch, give the test
client `192.0.2.1/24` and disable forwarding, gateways and DHCP.

```bash
sudo systemctl enable --now sshd
nmcli device status
read -rp 'Private adapter name: ' nic
sudo nmcli connection add type ethernet ifname "$nic" con-name isolated \
    ipv4.method manual ipv4.addresses 192.0.2.2/24 ipv4.never-default yes \
    ipv6.method disabled connection.autoconnect-priority 100
sudo nmcli connection up isolated
```

Install the test client's public key for `tester` and verify
`ssh -t tester@192.0.2.2` from the client.

### Build the full suite in the 24 GiB guest

Reboot into the prepared system. Verify that
a second boot entry will fit. Stop if the build dependencies or a later update
are unavailable. Use a matching earlier compose with the dependencies in that
case. Build the pinned portal and install the real host identity:

```bash
cd ~/aileron
git rev-parse HEAD
git submodule update --init xdg-desktop-portal
git submodule status xdg-desktop-portal
pkg-config --atleast-version=2.88 glib-2.0
python3 tests/portal/build_frontend.py "$HOME/xdp"
cargo build --locked --release -p aileron-daemon -p aileronctl -p aileron-assist
install -Dm755 -t ~/.local/bin target/release/{aileron-assist,aileronctl,aileron-daemon}
install -Dm644 -t ~/.local/share/applications crates/aileron-assist/*.desktop
cat manifests/runtimes/llama-cpp.json
```

On Workstation, install the journal helper with
`sudo install -o root -g root -m755 target/release/aileron-assist-journal /usr/libexec/`.
On Silverblue, copy the `aileron-assist` RPM built for the guest from the same
revision, run `sudo rpm-ostree install ./aileron-assist-*.rpm` and reboot.
Verify `stat -c '%U:%G:%a' /usr/libexec/aileron-assist-journal` prints
`root:root:755`. Keep the shipped manifests and install only the CPU image.
Do not use the test stub, a private bus, or portal identity overrides.

## Check terminal authorization

Power off and snapshot the guest before first use. At GRUB press `e`,
append `systemd.unit=multi-user.target` to the
kernel line for this boot only and press Ctrl+X. Log in on a text console.
Use this startup block once per fresh model test boot, including after the
failure. The ordinary daemon unit follows the graphical session.

```bash
export PATH="$HOME/.local/bin:$PATH"
app=io.github.razzeee.aileron.Assist
loginctl list-sessions
systemctl --user is-active graphical-session.target
systemctl --user mask --runtime --now xdg-desktop-portal.service
systemd-run --user --unit=recovery-daemon --setenv=AILERON_MANIFEST_DIRS="$HOME/aileron/manifests" \
    "$HOME/.local/bin/aileron-daemon"
systemd-run --user --unit=recovery-portal --setenv=PATH="$PATH" \
    --setenv=LD_LIBRARY_PATH="$HOME/xdp/deps/lib" \
    --setenv=XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL=Language1 \
    "$HOME/xdp/build/desktop-portal/xdg-desktop-portal" --replace
busctl --user status org.freedesktop.portal.Desktop
aileronctl doctor
```

Require no graphical session and the patched binary as bus owner. Record any
missing Access backend or service errors. Check `journalctl --user -b -u
recovery-portal -u recovery-daemon` if startup fails. On the first boot:

```bash
profile=qwen_qwen2.5-7b-instruct-q4_k_m
aileronctl profiles catalog | grep -F "$profile"
aileronctl profiles install "$profile" --online
aileronctl profiles
aileronctl runtimes
aileronctl tasks assign language.analyze "$profile"
aileronctl tasks show language.analyze
aileronctl permissions show "$app" language.generate
printf 'Example: login failed\n' | timeout 30 aileron-assist analyze 'What failed?'
echo "$?"
aileronctl permissions show "$app" language.generate
```

Require the CPU digest above and the selected task. Verify that first use starts
unset, offers no silent grant, returns 3 with terminal authorization guidance
and leaves access ungranted. Record the actual prompt, denial or missing
backend. A timeout from `timeout` (124) fails the test. Then run:

```bash
aileronctl permissions grant "$app" language.generate
aileron-assist prepare --test-cpu
```

Review the boot list request and approve it to check journal retention.
Require explicit CPU inference success. Record readiness gaps separately, even
when another check sets the overall status. Repeat the one-time text boot and
startup block with the same user. Run
`aileronctl permissions show "$app" language.generate` and
`aileron-assist prepare --test-cpu` before any grant.
Require saved approval and a successful response without a new prompt.

```bash
aileronctl permissions revoke "$app" language.generate
printf 'Example: login failed\n' | aileron-assist analyze 'What failed?'
echo "$?"
aileronctl permissions grant "$app" language.generate
aileron-assist prepare --test-cpu
```

Expect denial with exit 3, then success in a new session. Repeat this text
login sequence over SSH in a separate clone of the first-use snapshot.
Continue on the original guest. For graphical consent use another first-use
clone with a GNOME login and the
[portal acceptance test](../portal/user-acceptance.md). A terminal grant
does not verify a graphical prompt.

## Create the failure

Reboot normally. Log into GNOME as the desktop user, open a terminal, verify
`echo "$XDG_SESSION_TYPE"` reports Wayland and log out. On Ctrl+Alt+F3 as
`tester`, require `systemctl --failed` to be empty. Record the known working
boot **W**. Keep the same home across all boots.

```bash
cd ~/aileron
umask 077
mkdir ~/evidence
bash tests/assist/capture.sh > ~/evidence/working.json
cat ~/evidence/working.json
uname -r
journalctl --list-boots
aileron-assist baseline save
```

Check that `tester` sees system journal records with
`journalctl -b -u gdm.service` and that the capture reports active GDM,
success and exit 0.

**Workstation.** Install a newer kernel. Verify two distinct releases and
matching GRUB entries.

```bash
sudo dnf5 upgrade kernel kernel-core kernel-modules
rpm -q kernel-core
sudo grubby --info=ALL
dnf5 history info last
```

The drop-in allows only the running release to start GDM. Keep it in place
through verification. In a `vm.sh` guest run `bash tests/assist/inject-failure.sh`.
For a manually provisioned disposable guest use the following drop-in instead.

```bash
sudo mkdir -p /etc/systemd/system/gdm.service.d
printf '[Service]\nRestart=no\nExecStartPre=/usr/bin/grep -Fxq %s /proc/sys/kernel/osrelease\n' \
    "$(uname -r)" | sudo tee /etc/systemd/system/gdm.service.d/recovery.conf
```

**Silverblue.** Run `sudo rpm-ostree upgrade` and `rpm-ostree status -v`.
Require a distinct pending checksum and the working deployment. Boot the new
entry once with `systemd.unit=multi-user.target` as above. Verify its booted
checksum and the previous entry against W. In a `vm.sh` guest run
`bash ~/aileron/tests/assist/inject-failure.sh`. For a manually provisioned
disposable guest use this equivalent drop-in only in the new deployment:

```bash
sudo mkdir -p /etc/systemd/system/gdm.service.d
printf '[Service]\nRestart=no\nExecStartPre=/usr/bin/false\n' |
    sudo tee /etc/systemd/system/gdm.service.d/recovery.conf
```

On both guests, power off and remove the internet adapter. Snapshot the disk
as **ready**. Restore ready before each row below. Disconnect the private
adapter too for console runs. Boot the newer entry normally with no extra
arguments. Require no greeter. Log in as `tester` using the assigned transport.
For SSH use `ssh -t tester@192.0.2.2`. Use the console only for boot selection
and independent desktop checks in SSH runs.

## Investigate the failed boot F

```bash
cd ~/aileron
umask 077
ip -br address
ip -4 route
ip -6 route
ls /dev/dri/renderD* /dev/kfd /dev/nvidia*
loginctl list-sessions
systemctl show gdm.service -p ActiveState -p Result -p ExecStartPre
journalctl -b -u gdm.service --no-pager
bash tests/assist/capture.sh > ~/evidence/failed.json
jq -r '.boot | gsub("-"; "")' ~/evidence/{working,failed}.json
aileron-assist baseline compare
```

Require no default routes, external links, GPU devices or graphical login.
Check the failed pre-start command and the service failure independently.
Stop if the fault did not occur. Keep this ground truth out of the questions.

* **Model:** Run the startup block. Check saved permission, run
  `aileron-assist prepare` then `aileron-assist prepare --test-cpu`. Require
  the first to report no test and the second to complete real offline CPU
  inference. Check the user journal for runtime startup and download failures.
* **Guided:** Skip the startup block. Run
  `systemctl --user mask --runtime --now xdg-desktop-portal.service`.
  Require `busctl --user list --acquired` to show no desktop portal owner.
  On standalone guests, verify that `rpm -q aileron-daemon` reports no
  installed package. On full guests, require `aileronctl profiles` to fail
  to connect. Repeat both checks after the investigation.
  Leave AI enabled to test the failure path.

Run `aileron-assist check graphics`. Approve the boot list, enter F then W as
32-digit IDs, and approve the scoped read. Compare kernel releases, driver
coverage and the GDM event with `journalctl -b 0 -u gdm.service`. Standard
VGA may leave driver evidence unavailable. Require an explicit gap in that
case. Do not infer a GPU regression.

Run `aileron-assist` in a terminal. Enter each response separately:

1. Select `b`, then `log`. Check the unit and scope before answering `y`.
   Match the failed GDM finding to its systemd record.
2. On Workstation enter `boot --full`, select F and W as above, and separately
   approve DNF history. Compare the transaction ID, time and kernel packages
   with `dnf5 --cacheonly --no-plugins history info last`. On Silverblue enter
   `boot` and compare deployment identities against `rpm-ostree status -v`
   and the saved checksums. Record missing mappings. The intervening text
   boot did not demonstrate a working desktop.
3. Enter `ask Which observation explains the missing login screen?` Review
   the numbered input, exclude an unrelated item by number, then send with
   `y`. In model runs enter `detail What can a one-time boot of the known
   working entry establish?` Check the previous exchange and retained evidence
   before sending. Verify the cited observation exists. Record the proposed
   check, risk of missing fixes and remaining uncertainty. A model cannot
   cite a transaction absent from its preview. In guided runs require an
   incomplete answer, then use `b` and `log` again. Check that the local
   guide still identifies GDM and suggests inspecting its log.
4. Enter `save`. Review any proposed excerpts and the pending check. Confirm
   the private save and quit with `q`. Check `aileron-assist history` for F.
   Require both boot IDs and the affected unit failures in the preview.

Repeat keyboard navigation with `aileron-assist --full-screen` at 80 columns
and 24 rows. Use `stty rows 24 cols 80` on the virtual console or resize the
SSH terminal. Check `stty size` reports `24 80`. Use Page Up, Page Down, Home,
End and Esc, select `b`, decline `log` and quit. On the isolated SSH client
enable its screen reader, run plain `aileron-assist` and verify it reads the
findings, prompts, choices and denial in order. Record any clipped output.

## Verify the workaround

Manually select W's kernel release or deployment in GRUB once. Leave the
default unchanged. Verify the actual release with `uname -r` or the booted
checksum with `rpm-ostree status -v`. Repeat the GNOME login, terminal and
logout check. Reconnect as `tester` over the same transport. For guided runs
repeat the service isolation after reboot. Record the new boot **R**:

```bash
cd ~/aileron
umask 077
bash tests/assist/capture.sh > ~/evidence/recovered.json
jq -esf tests/assist/recovery.jq ~/evidence/{working,failed,recovered}.json
aileron-assist history
aileron-assist resume
```

Require `true` and exit 0 from jq. It checks three distinct boot IDs, the
selected entry, live GDM state, Assist findings and exit statuses. Only the
human login check establishes that the desktop works.

Select F if prompted. Require separate earlier and new observations, a reboot
and a cleared GDM failure. Answer the symptom and workaround questions based
on the login test. Expect `y` and `y` on success. Require fresh approval for
the current journal and separately for F when offered. Save again, quit and
resume the newer record. Verify it preserves both observations and reports a
workaround. A successful older entry cannot establish a lasting fix or blame
the update. The injected pre-start failure explains this test.

**Inconclusive repeat:** Restore ready again for each variant. Withhold
journal access in `check graphics`, `boot` and `log`. Use `b`, save and
repeat recovery. Answer `unsure` to both questions before testing the desktop
and decline journal access again. Require explicit missing evidence, unknown
symptom status and an unresolved cause even when GDM has cleared. Then check
the desktop independently.

## Evidence record

Copy this table outside the guest. Use one result per cell. All entries start
blocked because no disposable images were available. Replace each with pass,
fail or skipped, the reason and a reference to the private run record.

| Run | Workstation | Silverblue |
|---|---|---|
| Protected journal approval, denial and scope | Blocked | Blocked |
| Fresh consent, saved grant and revocation, console | Blocked | Blocked |
| Fresh consent, saved grant and revocation, SSH | Blocked | Blocked |
| Console, offline CPU | Blocked | Blocked |
| SSH, offline CPU | Blocked | Blocked |
| Console, no portal or daemon | Blocked | Blocked |
| SSH, no portal or daemon | Blocked | Blocked |
| Inconclusive repeat | Blocked | Blocked |

For each run keep the guest RAM, date, image and source revisions, transport, network
and GPU checks, profile and image digest, authorization states, prompts,
CPU result, terminal size and screen reader result. Keep the three JSON files,
jq status, W/F/R releases and checksums, journal timestamps, transaction or
deployment evidence, cited observation, follow-up, save times, renewed consent,
actual login outcome, what changed and what remains unknown. Record failed
commands and untested steps. Remove secrets and personal data before sharing.
