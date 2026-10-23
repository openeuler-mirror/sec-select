# CCA RA-TLS

English | [中文](README_CN.md)

Remote attestation TLS for Arm CCA (Confidential Compute Architecture). The solution binds environment evidence to a TLS connection to inform data and key delivery in confidential computing workloads.

## Overview

CCA RA-TLS embeds CCA attestation evidence in TLS certificates and verifies the peer's evidence and its binding to the current connection during connection establishment. Applications can configure initial measurement and platform software policies to decide whether to accept the peer environment.

This directory contains two implementations:

- **C / RATS-TLS**: patches adding CCA evidence collection, verification, and command-line samples to a specific upstream RATS-TLS revision.
- **Rust / ratls-rust**: an independent implementation with a Rust API, a C ABI shared library, and client/server samples supporting rootfs/FDE key transfer.

By default, the client verifies the CCA server. In mutual mode, both peers generate and verify evidence. Verification runs at the communication endpoints; the current samples do not require a separate attestation service or resource broker.

## Trust Flow

The following flow describes the Rust implementation:

```text
Client initiates an RA-TLS connection
  └─ CCA server generates evidence bound to the handshake context
       └─ Evidence is exchanged through the TLS certificate
            └─ Client verifies evidence, connection bindings, and configured policies
                 └─ RA-TLS API returns the verified connection
                      └─ Application sends data or disk keys after configured checks pass
```

## Environment

| Item | Description |
| --- | --- |
| Evidence producer | A CCA-capable Linux environment with an accessible TSM report interface |
| One-way verifier | A Linux environment with connectivity to the server; local CCA evidence generation is not required |
| Mutual attestation | Both peers must support CCA evidence generation |
| Build dependencies | Specific to the C or Rust implementation; see the respective documentation |

## How It Works

### Handshake-Bound Attestation

The Rust implementation uses handshake-bound remote attestation. After obtaining the handshake context, the server generates evidence that binds the certificate public-key digest, handshake random, and ClientHello key-exchange parameter digest. It sends the evidence to the client through its TLS certificate.

The client verifies the attestation chain, token signatures, and connection bindings, then applies the configured Realm Initial Measurement (RIM) and platform software policies.

![Handshake-bound attestation and connection bindings](docs/images/handshake-verification.png)

[PlantUML source](docs/images/handshake-verification.puml)

In the Rust implementation, evidence verification and policy callbacks run after the underlying TLS handshake completes but before the RA-TLS API returns. The API exposes the connection to the local application only after all these checks pass; otherwise, it returns an error. In mutual mode, each peer verifies the other.

### Post-Handshake Attestation

A post-handshake scheme establishes a TLS channel first, then exchanges challenges and evidence through an application protocol. TLS establishment and environment attestation are separate steps. The application remains unauthorized to release sensitive data or keys until attestation succeeds.

For a client verifying a server:

1. The peers complete the TLS handshake and establish an encrypted channel. The CCA environment has not yet been verified.
2. The client sends a fresh random challenge over that channel.
3. The server binds the challenge and a value identifying the current TLS channel into newly generated CCA evidence and returns it. Channel binding can use a value exported by both peers from the current TLS session; both sides must agree on the export and encoding rules.
4. The client verifies the attestation chain, signatures, challenge, and channel binding, then applies its environment policy.
5. On success, the client permits business data to be sent over the same channel. On failure, it terminates the session. Mutual attestation requires each peer to challenge and verify the other.

![Post-handshake attestation scheme](docs/images/post-handshake-verification.png)

[PlantUML source](docs/images/post-handshake-verification.puml)

The random challenge establishes evidence freshness, while channel binding ties the evidence to the current TLS session. Sending evidence over an encrypted channel alone does not establish that binding. This flow is an application-layer remote attestation protocol, not TLS 1.3 post-handshake client certificate authentication.

### Scheme Used in This Repository

**Both C / RATS-TLS and Rust / ratls-rust currently use handshake-bound attestation.** The post-handshake scheme is described as an alternative architecture only; this repository provides neither an implementation nor a configuration switch for it.

The distinction is how evidence is exchanged and integrated with connection establishment: the current implementations carry evidence in TLS certificates exchanged during the handshake, while the post-handshake scheme exchanges challenges and evidence in separate application messages after TLS establishment. Rust performs verification after underlying TLS completion but before the RA-TLS API returns; this does not change its classification as handshake-bound attestation. Subsequent log and baseline checks are supplementary verification, not post-handshake remote attestation.

Both architectures require explicit environment acceptance policies and application control over sensitive resource delivery. Neither inherently provides continuous integrity monitoring. The current key-transfer sample only sends and saves keys; disk unlocking, storage permissions, and key lifecycle management remain integration responsibilities.

## Directory Structure

```text
cca-rats-tls/
├── README.md           # English solution overview
├── README_CN.md        # Chinese solution overview
├── docs/images/        # Architecture diagrams and PlantUML sources
├── rats-tls/           # Upstream RATS-TLS CCA patches and deployment guide
└── ratls-rust/          # Independent Rust implementation, C API, and samples
```

## Deployment and Integration

| Document | Contents |
| --- | --- |
| [C installation and usage guide (Chinese)](rats-tls/cca-install-and-usage.md) | Upstream revision, dependencies, patch installation, deployment checks, and limitations |
| [Rust Chinese README](ratls-rust/README.md) | Building, running, certificate configuration, C integration, and extension development |
| [Rust English README](ratls-rust/README.en.md) | English documentation for the Rust implementation |
| [Rust CLI reference (Chinese)](ratls-rust/docs/cli-usage.md) | Arguments, defaults, policy file formats, and configuration constraints |

Consult each implementation's documentation for its arguments, baseline formats, and protocol details; do not assume direct interoperability. The C patch series does not include the Rust sample's key-transfer functionality.

## License

The repository license is [Mulan PSL v2](../../LICENSE). The Rust workspace metadata currently declares `Apache-2.0`, which differs from the repository and source-file notices and requires maintainer reconciliation. Third-party code retains its respective license notices.
