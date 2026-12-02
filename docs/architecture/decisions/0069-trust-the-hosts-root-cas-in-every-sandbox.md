# 69. Trust the host's root CAs in every sandbox

## Status

Accepted. Extends
[ADR 0018](0018-enforce-egress-with-microsandboxs-network-policy.md) and
[ADR 0068](0068-trust-the-interception-ca-in-docker-containers-through-a-runc-wrapper.md).

## Context

Corporate networks often inspect TLS with a proxy such as Zscaler, Netskope or
Cloudflare Warp. It re-signs every HTTPS connection with its own root CA, which
IT installs in the host's system trust store. A sandbox reaches the internet
through the host's network, so its connections are re-signed too, but its guest
trusts only the roots of its image.

There are two cases:

- **Without TLS interception**, the guest connects to the upstream servers
  directly, and every HTTPS request fails the certificate check, because the
  guest doesn't know the proxy's CA.
- **With TLS interception**, from an enforced network policy or a secret,
  microsandbox's proxy on the host connects upstream and verifies the servers
  against the host's trust store, which knows the proxy's CA. The guest trusts
  microsandbox's interception CA. HTTPS on port 443 works, but TLS on other
  ports isn't intercepted and fails like in the first case.

microsandbox can write the roots of the host's trust store to
`/.msb/tls/host-cas.pem` in the guest (`trust_host_cas`). The guest agent then
appends them to the system bundle `/etc/ssl/certs/ca-certificates.crt`. It
doesn't point `SSL_CERT_FILE` and similar variables at the bundle for them, and
doesn't add them to the certificate directory. Node, Python's `requests` and
JDKs bring their own roots and ignore the system bundle. The interception CA had
the same problem, which fbkd solved with variables, a Java trust store and a
runc wrapper for Docker, but only for sandboxes with TLS interception.

The host's trust store is the operating system's: the Keychain on macOS, the
Windows certificate store, and the system bundle on Linux. `fbk` doesn't pass
`SSL_CERT_FILE` and `SSL_CERT_DIR` from the shell to `fbkd`, because a
workspace's mise config can set them to paths that hold no roots on the host.

## Decision

fbkd treats the host's roots like the interception CA, in every sandbox with a
network, with or without TLS interception:

- It creates every sandbox with a network with `trust_host_cas`, so the guest's
  system bundle holds the host's roots.
- Right after each boot, before it installs the mise tools, it writes
  Firebrick's own bundle `/etc/firebrick/ca-certificates.crt`: the image's
  system bundle, from the Debian, RHEL or SUSE path, followed by `host-cas.pem`
  and `ca.pem`. Its path is the same on every distribution, and
  `update-ca-certificates` doesn't rebuild it without the CAs.
- It points `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE` and
  `NODE_EXTRA_CA_CERTS` at that bundle, unless the spec's `env` sets them, and
  records them in the `firebrick.env` label like `JAVA_TOOL_OPTIONS`.
- It builds the Java trust store from that bundle and sets `JAVA_TOOL_OPTIONS`.
- In the same step, it writes each certificate of `host-cas.pem` and `ca.pem` to
  its own file in `/etc/ssl/certs` and rehashes the directory, for clients that
  only read `SSL_CERT_DIR`.
- The runc wrapper appends both files that exist to the containers' bundles,
  acts when either exists, and mounts Firebrick's bundle into containers whose
  image has no system bundle.

A sandbox without a network gets none of these, because it trusts no CAs beyond
its image's.

## Consequences

- A sandbox works behind a TLS-inspecting proxy whose CA is in the host's system
  trust store, with and without TLS interception, for OpenSSL, curl, Python,
  Node, Java and Docker containers.
- A CA that a user only names in `SSL_CERT_FILE` or `SSL_CERT_DIR` on the host
  is not trusted; it has to be in the system trust store.
- A value the image sets for one of the four bundle variables is hidden by
  Firebrick's; set it in the spec's `env` instead.
- The guest trusts every root the host trusts. These are public certificates,
  and the guest already trusts most of them through its own bundle.
- Every JVM in a sandbox with a network prints `Picked up JAVA_TOOL_OPTIONS:
  ...`, and an image without OpenSSL 3.2 makes `fbk start` warn that Java won't
  trust HTTPS, also without TLS interception. Java then fails HTTPS, because
  `JAVA_TOOL_OPTIONS` names a store that doesn't exist.
- microsandbox has no API to change `trust_host_cas` on an existing sandbox, so
  a sandbox created before this change gets the host's roots the next time it's
  recreated: by a change to its network settings, an `fbk upgrade` to a new
  image, or `fbk rm` and `fbk start`. It gets Firebrick's bundle, the variables
  and the Java trust store on its next start.
