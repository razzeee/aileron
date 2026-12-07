# Test Aileron on Fedora Workstation 45 (x86_64)

Use a disposable GNOME login or a virtual machine. The RPM installs
system-wide, but the patched portal runs only in the test login.

Download the host RPM,
`xdg-desktop-portal`, `xdg-desktop-portal-validate-icon` and `aileron-demo.flatpak` from the
[same prerelease](https://github.com/razzeee/aileron/releases) into an empty
directory. Run the commands from that directory.

## Install and start

```sh
sudo dnf install ./aileron-*.x86_64.rpm libdex xdg-desktop-portal-gnome xdg-desktop-portal-gtk
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user ./aileron-demo.flatpak
systemctl --user daemon-reload
systemctl --user start aileron-daemon
```

Copy the preview portal to your home directory and start it in place of the
system portal. Leave the preview portal running in this terminal.

```sh
install -Dm755 ./xdg-desktop-portal ~/.local/libexec/aileron-preview/xdg-desktop-portal
install -Dm755 ./xdg-desktop-portal-validate-icon ~/.local/libexec/aileron-preview/xdg-desktop-portal-validate-icon
systemctl --user stop xdg-desktop-portal.service
XDP_VALIDATE_ICON="$HOME/.local/libexec/aileron-preview/xdg-desktop-portal-validate-icon" \
  XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL="${XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL:+$XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL,}Language1,SpokenLanguage1,Vision1" \
  ~/.local/libexec/aileron-preview/xdg-desktop-portal --replace
```

## Get a summary

1. In a second terminal, run `aileronctl doctor`. Check that the model portal
   interfaces and daemon are available. On a fresh install, expect runtime
   manifests, zero installed runtime images, and no task assignments.
2. Open **Aileron**. In **Task Assignments**, select **Summarize text**. Install a compatible
   profile, wait for the model and runtime to download, and assign it to the task.
3. Run `flatpak run io.github.razzeee.aileron.Demo`. Open **Text**, enter
   "On Friday the town library opened a reading room with twelve seats.
   Volunteers donated the furniture." Select **Summarize**. In the permission
   dialog, check **Allow access**, then select **Save decision**. Check that
   the summary describes the reading room and the demo shows **Summary complete**.

If reporting a failure, include the prerelease tag, selected profile, the
step that failed, and the output of `aileronctl doctor` from the test login.

## Restore the desktop

Press Ctrl+C in the preview portal terminal, then run:

```sh
systemctl --user start xdg-desktop-portal.service
systemctl --user stop aileron-daemon
flatpak uninstall --user io.github.razzeee.aileron.Demo
rm ~/.local/libexec/aileron-preview/xdg-desktop-portal
rm ~/.local/libexec/aileron-preview/xdg-desktop-portal-validate-icon
sudo dnf remove aileron
```

This leaves downloaded models and runtimes in the test user's data directory.
