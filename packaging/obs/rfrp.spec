# Cargo release builds contain no DWARF sources for an RPM debugsource subpackage.
%global debug_package %{nil}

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
Client and gateway for rfrp.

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

%prep
%setup -q
tar -xf crates.tar

%build
export CARGO_HOME="$PWD/.cargo-home"
cargo build --frozen --release -j %{_smp_build_ncpus} --bin rfrpc --bin rfrps

%check
target/release/rfrpc --version
target/release/rfrps --version

%install
install -d %{buildroot}%{_bindir}
install -m 0755 target/release/rfrpc target/release/rfrps %{buildroot}%{_bindir}/

# Older packages only unregistered their own candidate on final removal.
%post -n rfrpc
if [ "$1" -gt 1 ] && grep -Fxq '%{_libexecdir}/rfrpc/rfrp-backup' /var/lib/alternatives/rfrp-backup 2>/dev/null; then
    /usr/sbin/alternatives --remove rfrp-backup %{_libexecdir}/rfrpc/rfrp-backup
fi

%post -n rfrps
if [ "$1" -gt 1 ] && grep -Fxq '%{_libexecdir}/rfrps/rfrp-backup' /var/lib/alternatives/rfrp-backup 2>/dev/null; then
    /usr/sbin/alternatives --remove rfrp-backup %{_libexecdir}/rfrps/rfrp-backup
fi

%files -n rfrpc
%license LICENSE licenses/*
%{_bindir}/rfrpc

%files -n rfrps
%license LICENSE licenses/*
%{_bindir}/rfrps

%changelog
