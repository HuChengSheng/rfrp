Name:           rfrp
Version:        @VERSION@
Release:        1%{?dist}
Summary:        Reverse proxy and tunnel tools
License:        MIT
URL:            https://github.com/HuChengSheng/rfrp
Source0:        rfrp_%{version}.orig.tar.xz
BuildRequires:  rust >= 1.95
BuildRequires:  cargo
BuildRequires:  gcc-c++
BuildRequires:  cmake
BuildRequires:  make
BuildRequires:  perl
BuildRequires:  pkgconfig
ExclusiveArch:  x86_64 aarch64

%description
Client, gateway and backup utility for rfrp.

%package -n rfrpc
Summary:        rfrp tunnel client
Requires:       ca-certificates

%description -n rfrpc
Connect private services to a remote rfrp gateway.

%package -n rfrps
Summary:        rfrp reverse proxy gateway
Requires:       ca-certificates

%description -n rfrps
Accept tunnel clients and provide the embedded management console.

%package -n rfrp-backup
Summary:        Offline backup utility for rfrp

%description -n rfrp-backup
Back up and restore rfrp identities and configuration.

%prep
%setup -q
tar -xf crates.tar

%build
export CARGO_HOME="$PWD/.cargo-home"
cargo build --frozen --release -j %{_smp_build_ncpus} --bin rfrpc --bin rfrps --bin rfrp-backup

%check
target/release/rfrpc --version
target/release/rfrps --version
target/release/rfrp-backup --help

%install
install -d %{buildroot}%{_bindir}
install -m 0755 target/release/rfrpc target/release/rfrps target/release/rfrp-backup %{buildroot}%{_bindir}/

%files -n rfrpc
%license LICENSE licenses/*
%{_bindir}/rfrpc

%files -n rfrps
%license LICENSE licenses/*
%{_bindir}/rfrps

%files -n rfrp-backup
%license LICENSE licenses/*
%{_bindir}/rfrp-backup

%changelog
