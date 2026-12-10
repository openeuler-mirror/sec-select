%global debug_package %{nil}
%{!?_unitdir:%global _unitdir /usr/lib/systemd/system}

Name:           ratls
Version:        %{ratls_version}
Release:        %{ratls_release}%{?dist}
Summary:        Attested HTTP reverse proxy client and server
License:        MulanPSL-2.0
Source0:        ratls-%{version}.tar.gz
Provides:       user(ratls)
Provides:       group(ratls)
Requires(pre):  shadow-utils
Requires(post): systemd
Requires(preun): systemd
Requires(postun): systemd

%description
HTTP reverse proxy with TLS 1.3 and online GTA remote attestation, an HTTPS
client ingress, and a fixed upstream origin. Includes systemd
units for both roles and bundled public TLS certificates. GTA endpoints and server
name resolution must be configured before starting a service.

%prep
%setup -q

%build
# The packaging script supplies a release binary built for this host.

%install
install -d -m 0755 %{buildroot}/etc/ratls/bin
install -d -m 0750 %{buildroot}/etc/ratls/certs
install -m 0755 ratls %{buildroot}/etc/ratls/bin/ratls
install -m 0644 config/certs/server-chain.pem config/certs/tls-ca.pem %{buildroot}/etc/ratls/certs/
install -m 0640 config/server.yaml config/client.yaml %{buildroot}/etc/ratls/
install -d -m 0755 %{buildroot}%{_unitdir}
install -m 0644 deploy/systemd/ratls.service deploy/systemd/ratls-client.service %{buildroot}%{_unitdir}/

%pre
getent group ratls >/dev/null || groupadd --system ratls || exit 1
if ! getent passwd ratls >/dev/null; then
    useradd --system --gid ratls --home-dir /nonexistent --no-create-home \
        --shell /sbin/nologin ratls || exit 1
fi
if [ "$(id -u ratls)" = 0 ]; then
    echo 'Refusing to use a UID 0 ratls account.' >&2
    exit 1
fi

%post
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
fi
# Never start or restart automatically: restarting interrupts in-flight requests.

%preun
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
    systemctl disable --now ratls.service ratls-client.service >/dev/null 2>&1 || :
fi

%postun
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || :
fi

%files
%license LICENSE
%doc README.md docs
%dir /etc/ratls
%dir /etc/ratls/bin
%attr(0750,root,ratls) %dir /etc/ratls/certs
%attr(0755,root,root) /etc/ratls/bin/ratls
%config(noreplace) %attr(0640,root,ratls) /etc/ratls/server.yaml
%config(noreplace) %attr(0640,root,ratls) /etc/ratls/client.yaml
%config(noreplace) %attr(0644,root,ratls) /etc/ratls/certs/server-chain.pem
%config(noreplace) %attr(0644,root,ratls) /etc/ratls/certs/tls-ca.pem
%{_unitdir}/ratls.service
%{_unitdir}/ratls-client.service
