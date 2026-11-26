# Reproduction: `Could not write to memory BIO.` over mTLS TLS 1.3 (Rust `tonic` client -> C++ gRPC server)

This directory demonstrates the TSI SSL handshaker bug where a C++ gRPC server
fails a TLS 1.3 mTLS handshake with:

```text
E... ssl_transport_security.cc:2774] Could not write to memory BIO.
```

## Root Cause

In TLS 1.3 (1-RTT), a client (`rustls` / `tokio-rustls` / `tonic`) considers the
TLS handshake complete as soon as it receives the server's `Finished` flight and
emits its own `Certificate` + `CertificateVerify` + `ClientFinished`. It does
not wait for another server round-trip before sending HTTP/2 connection preface,
`SETTINGS`, `HEADERS`, and `DATA` frames.

When the C++ gRPC server reads `ClientFinished` together with more than the
default 17 KiB BoringSSL BIO pair capacity of pipelined HTTP/2 application data
in a single handshake read:

1. `ssl_handshaker_next_impl()` writes the first chunk to `impl->network_io` and
   drives `SSL_do_handshake()`, which consumes `ClientFinished` and finishes the
   handshake (`SSL_is_init_finished() == true`), leaving the trailing encrypted
   HTTP/2 frames buffered inside the BIO pair.
2. The `while` loop in `ssl_handshaker_next_impl()` does not stop when the
   handshake finishes; subsequent iterations keep calling
   `ssl_handshaker_process_bytes_from_peer()` -> `BIO_write()` while
   `ssl_handshaker_do_handshake()` returns `TSI_OK` without draining the BIO.
3. Once the 17 KiB BIO pair fills up, `BIO_write()` returns `-1`
   (`BIO_should_retry`), and `ssl_handshaker_process_bytes_from_peer()` logs
   `Could not write to memory BIO.` and fails the connection with
   `TSI_INTERNAL_ERROR`.

## Components

- **Proto**: `proto/word_count.proto` (`WordCountService.CountWords`)
- **Self-signed mTLS certs**: `certs/` (ECDSA P-256 CA + server + client certs;
  regenerate via `./certs/generate_certs.sh`)
- **C++ gRPC server**: `cpp_server/server.cc` (built against `//:grpc++` on
  `master` via Bazel, enforcing mTLS and TLS 1.3 only via
  `TlsServerCredentialsOptions`)
- **Rust gRPC client**: `rust_client/` using the latest released crates:
  - `tonic` `0.14.9` / `tonic-prost` `0.14.9` / `tonic-prost-build` `0.14.9`
  - `prost` `0.14.6`
  - `tokio` `1.54.1`
  - `rustls` `0.23.46` / `tokio-rustls` `0.26.6` / `rustls-pki-types` `1.16.0`

## Running the Reproduction

```bash
./repro/tsi_bio_mtls/run_repro.sh
```

The Rust client runs three phases against the C++ server:

1. **Phase 1 (Reused standard `tonic` mTLS channel)**: Sends payloads from
   `64 B` to `64 KiB` on a single established channel. All succeed because the
   TLS handshake already completed before large payloads are sent.
2. **Phase 2 (Vanilla `tonic` `ClientTlsConfig` + `connect_lazy()` bursts)**:
   Uses 100% standard `tonic` with concurrent fresh connections across payload
   sizes (`1 KiB`, `8 KiB`, `14 KiB`, `24 KiB`, `32 KiB`, `64 KiB`). Payloads
   `<= 14 KiB` always succeed; payloads `>= 24 KiB` fail whenever
   `ClientFinished` and pipelined HTTP/2 `DATA` land in the same server read,
   producing `Could not write to memory BIO.` on the server.
3. **Phase 3 (Deterministic TLS 1.3 pipelined sweep)**: Uses an explicit
   TLS 1.3-only `rustls` connector that coalesces `ClientFinished` with the
   immediately-following HTTP/2 request (matching TCP GRO / proxy / tunnel /
   busy-server behavior), demonstrating the exact 17 KiB BIO threshold on single
   requests (`<= 14 KiB` OK, `>= 20 KiB` fails with `Could not write to memory BIO.`).
