Name:           nirc-rs
Version:        0.12.0
Release:        1%{?dist}
Summary:        multi-protocol terminal chat client

License:        GPL-3.0-or-later
URL:            https://git.dcos.net/dcosnet/nirc-rs
Source0:        %{url}/archive/v%{version}/nirc-rs-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  sqlite-devel
BuildRequires:  pkg-config

%description
nirc-rs is a terminal chat client built with ratatui. It speaks IRC (TLS,
SASL, IRCv3, DCC file transfers), Matrix (with E2EE), ADC/DC++, Discord
and Stoat.

%prep
%autosetup

%build
cargo build --release

%install
install -Dm755 target/release/nirc-rs %{buildroot}%{_bindir}/nirc-rs
install -Dm644 man/man1/nirc.1 %{buildroot}%{_mandir}/man1/nirc.1

%check
cargo test --release

%files
%license LICENSE
%doc README.md QUICKSTART.md NOTICES.md
%{_bindir}/nirc-rs
%{_mandir}/man1/nirc.1*

%changelog
* Fri Dec 25 2026 Jeremy Anderson <noreply@dcos.net> - 0.12.0-1
- DCTS client (socket.io, proof of work, channels, history)
* Fri Dec 25 2026 Jeremy Anderson <noreply@dcos.net> - 0.11.0-1
- Stoat client; IRC DCC file transfers; ADC downloads and hub passwords
- Spacebar and Nerimity removed
* Wed Jul 29 2026 Jeremy Anderson <noreply@dcos.net> - 0.10.2-1
- BitChat P2P module withdrawn
* Sat Jul 19 2025 Jeremy Anderson <noreply@dcos.net> - 0.5.0-1
- Initial RPM packaging
