Name:           aileron
Version:        0.1.0
Release:        0.preview.%{preview_number}%{?dist}
Summary:        Local model manager and user service
License:        GPL-3.0-or-later
URL:            https://github.com/razzeee/aileron
Source0:        aileron-host.tar.gz
Requires:       aileron-daemon = %{version}-%{release}

%global debug_package %{nil}

%description
Aileron's graphical management app.

%package daemon
Summary:        Local inference service and command line management
Requires:       skopeo
Requires:       crun
Requires:       systemd

%description daemon
Per-user inference service, catalogs and aileronctl.

%package assist
Summary:        Diagnose desktop startup failures in a terminal
Requires:       /usr/bin/pkexec
Requires:       systemd
Suggests:       aileron-daemon

%description assist
Read-only terminal diagnostics with optional local inference.

%install
mkdir -p %{buildroot}
tar -xf %{SOURCE0} -C %{buildroot}

%files
%{_bindir}/aileron
%{_datadir}/applications/io.github.razzeee.aileron.desktop
%{_datadir}/icons/hicolor/*/apps/io.github.razzeee.aileron*.svg
%{_datadir}/metainfo/io.github.razzeee.aileron.metainfo.xml

%files daemon
%{_bindir}/aileronctl
%{_bindir}/aileron-daemon
%{_prefix}/lib/systemd/user/aileron-daemon.service
%{_datadir}/aileron/

%files assist
%{_bindir}/aileron-assist
%attr(0755,root,root) %{_libexecdir}/aileron-assist-journal
%{_datadir}/applications/io.github.razzeee.aileron.Assist.desktop
