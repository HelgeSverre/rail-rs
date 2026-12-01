# Security policy

## Supported versions

Only the latest release receives fixes. RAIL's data retention policy means links you created with
older releases remain provisioned at every vendor regardless.

## Reporting a vulnerability

Report vulnerabilities privately through GitHub's
[private vulnerability reporting](https://github.com/HelgeSverre/rail-rs/security/advisories/new).
Do not open a public issue.

Include the affected version, your topology (how many tiers, which vendors), and steps to
reproduce. You will get an acknowledgement within a week. Mission-critical deployments are
supported on a best-effort basis by nobody, but security reports are read.

## Scope

In scope: RAIL itself, its container image, its Helm chart, and its release artifacts.

Out of scope: the third-party URL shorteners RAIL balances across. If is.gd starts redirecting
your links to a casino, RAIL evicts that mirror within one sweep; report the hijack to is.gd.

## Verifying releases

Every release archive is signed with Sigstore (keyless, through GitHub Actions OIDC) and carries
SLSA build provenance. The container image is signed and attested the same way. A CycloneDX
SBOM is attached to every release.

```sh
# Build provenance (archives and image)
gh attestation verify rail-aarch64-apple-darwin.tar.gz --repo HelgeSverre/rail-rs
gh attestation verify oci://ghcr.io/helgesverre/rail-rs:0.4.0 --repo HelgeSverre/rail-rs

# Sigstore signature on an archive
cosign verify-blob rail-aarch64-apple-darwin.tar.gz \
  --bundle rail-aarch64-apple-darwin.tar.gz.sigstore.json \
  --certificate-identity-regexp '^https://github.com/HelgeSverre/rail-rs/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```
