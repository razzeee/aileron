Name:           aileron
Version:        0.1.0
Release:        0.preview.%{preview_number}%{?dist}
Summary:        Local model manager and user service
License:        GPL-3.0-or-later
URL:            https://github.com/razzeee/aileron
Source0:        aileron-host.tar.gz
Requires:       skopeo
Requires:       crun
Requires:       systemd

%global debug_package %{nil}

%description
Aileron's management app, diagnostics, model and runtime catalogs, and
per-user inference service for testing the experimental model portals.

%install
mkdir -p %{buildroot}
tar -xf %{SOURCE0} -C %{buildroot}

%files
%{_bindir}/aileron
%{_bindir}/aileronctl
%{_bindir}/aileron-assist
%{_bindir}/aileron-daemon
%{_prefix}/lib/systemd/user/aileron-daemon.service
%{_datadir}/aileron/
%{_datadir}/applications/io.github.razzeee.aileron.desktop
%{_datadir}/applications/io.github.razzeee.aileron.Assist.desktop
%{_datadir}/icons/hicolor/*/apps/io.github.razzeee.aileron*.svg
%{_datadir}/metainfo/io.github.razzeee.aileron.metainfo.xml
