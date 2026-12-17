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
Client, gateway and backup utility for rfrp.

%package -n rfrpc
Summary:        rfrp tunnel client
Requires:       ca-certificates
Requires(post): /usr/sbin/alternatives
Requires(preun): /usr/sbin/alternatives

%description -n rfrpc
Connect private services to a remote rfrp gateway. Includes rfrp-backup.

%package -n rfrps
Summary:        rfrp reverse proxy gateway
Requires:       ca-certificates
Requires(post): /usr/sbin/alternatives
Requires(preun): /usr/sbin/alternatives

%description -n rfrps
Accept tunnel clients and provide the embedded management console.
Includes the rfrp-backup utility.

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
install -m 0755 target/release/rfrpc target/release/rfrps %{buildroot}%{_bindir}/
for role in rfrpc rfrps; do
    install -Dm 0755 target/release/rfrp-backup %{buildroot}%{_libexecdir}/$role/rfrp-backup
done

%post -n rfrpc
/usr/sbin/alternatives --install %{_bindir}/rfrp-backup rfrp-backup %{_libexecdir}/rfrpc/rfrp-backup 10

%preun -n rfrpc
if [ "$1" -eq 0 ]; then
    /usr/sbin/alternatives --remove rfrp-backup %{_libexecdir}/rfrpc/rfrp-backup
fi

%post -n rfrps
/usr/sbin/alternatives --install %{_bindir}/rfrp-backup rfrp-backup %{_libexecdir}/rfrps/rfrp-backup 20

%preun -n rfrps
if [ "$1" -eq 0 ]; then
    /usr/sbin/alternatives --remove rfrp-backup %{_libexecdir}/rfrps/rfrp-backup
fi

%files -n rfrpc
%license LICENSE licenses/*
%{_bindir}/rfrpc
%{_libexecdir}/rfrpc/

%files -n rfrps
%license LICENSE licenses/*
%{_bindir}/rfrps
%{_libexecdir}/rfrps/

%changelog
