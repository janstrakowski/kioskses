%global debug_package %{nil}

Name:           kioskses
Version:        0.2.0
Release:        1%{?dist}
Summary:        Manage named permanent shell sessions through a manager daemon

License:        LicenseRef-MITNC-1.1
URL:            https://github.com/janstrakowski/kioskses
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz

BuildRequires:  gcc
BuildRequires:  systemd-rpm-macros
Requires:       systemd
Requires:       acl

%description
KioskSes is a Linux service for spawning persistent terminal sessions and
sending input / receiving output concurrently from multiple clients, with
automatic restarts, autostart on daemon boot, per-user execution, and
fine-grained file/ACL permissions.

%prep
%autosetup -n %{name}-%{version} -a 1
mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

%build
cargo build --release --offline --locked

%install
install -D -m 0755 target/release/kioskses %{buildroot}%{_bindir}/kioskses
install -D -m 0644 packaging/kioskses.service %{buildroot}%{_unitdir}/kioskses.service

%post
%systemd_post kioskses.service

%preun
%systemd_preun kioskses.service

%postun
%systemd_postun_with_restart kioskses.service

%files
%license LICENSE
%doc README.md
%{_bindir}/kioskses
%{_unitdir}/kioskses.service

%changelog
* Tue Dec 29 2026 Jan Aleksander Strąkowski <janstrakowski@proton.me> - 0.2.0-1
- Add per-session working directory (workdir) setting, CLI/BIOS commands, and permission target

* Tue Dec 29 2026 Jan Aleksander Strąkowski <janstrakowski@proton.me> - 0.1.1-1
- Default client socket path to /run/kioskses/control.sock for non-root users
- Change acl dependency from Recommends to Requires

* Tue Dec 29 2026 Jan Aleksander Strąkowski <janstrakowski@proton.me> - 0.1.0-1
- Initial AlmaLinux RPM package
