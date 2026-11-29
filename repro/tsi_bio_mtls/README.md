# Reproduction: `Could not write to memory BIO.` over mTLS TLS 1.3 (Rust `tonic` vs C++ gRPC client -> C++ gRPC server)

This directory demonstrates the TSI SSL handshaker bug where a C++ gRPC server
fails a TLS 1.3 mTLS handshake against a Rust `tonic` client with:

```text
E... ssl_transport_security.cc:2774] Could not write to memory BIO.
```

It also includes an equivalent **C++ gRPC client** (`cpp_client/client.cc`)
sending the exact same payload sizes and concurrent fresh-connection bursts to
demonstrate that the bug does **not** reproduce with a C++ gRPC client and
explain why.

---

## High-Level Architecture & Request Flow

```mermaid
flowchart LR
    subgraph Clients["Clients (mTLS, TLS 1.3, self-signed CA)"]
        R["Rust Client (tonic 0.14.9 + hyper 1.13 + h2 0.4 + rustls 0.23.46)"]
        C["C++ Client (gRPC C++ Chttp2Connector + BoringSSL)"]
    end

    subgraph Server["C++ gRPC Server (mTLS, TLS 1.3 only)"]
        EE["PosixEndpointImpl recvmsg (up to 64 KiB)"]
        SH["SecurityHandshaker ssl_handshaker_next_impl()"]
        BIO["BoringSSL BIO Pair (17 KiB ring buffer)"]
        EP["grpc_secure_endpoint (post-handshake frame protector)"]
        SVC["WordCountService::CountWords"]
    end

    R -- "ClientFinished + pipelined HTTP/2 HEADERS+DATA (>17 KiB) BEFORE server SETTINGS" --> EE
    C -- "ClientFinished + tiny HTTP/2 preface/SETTINGS (~60 B); WAITS for server SETTINGS" --> EE

    EE -- "During TLS handshake" --> SH
    SH -- "BIO_write() loop" --> BIO
    BIO -. "Rust (>17 KiB): overflows BIO -> Could not write to memory BIO." .-> SH
    SH -- "Handshake OK" --> EP
    EP -- "Post-handshake RPC DATA" --> SVC
```

---

## Detailed Sequence Diagrams

### 1. Rust `tonic` Client -> C++ gRPC Server (FAILS for payloads > 17 KiB)

In TLS 1.3 (1-RTT), `rustls` finishes the client handshake as soon as it emits
`ClientFinished`. Per RFC 9113 §3.4, `hyper`/`h2` immediately pipelines the
HTTP/2 connection preface, `SETTINGS`, `HEADERS`, and up to the default
65,535-byte initial flow-control window of `DATA` frames **without waiting for
the server's HTTP/2 `SETTINGS` frame**.

```mermaid
sequenceDiagram
    autonumber
    participant App as Rust App (tonic 0.14.9)
    participant H2 as hyper 1.13 / h2 0.4
    participant TLS as tokio-rustls 0.26 / rustls 0.23
    participant TCP as Kernel TCP Buffer
    participant SH as C++ Server SecurityHandshaker
    participant BIO as BoringSSL BIO Pair (17 KiB)

    App->>H2: CountWords(64 KiB text) on connect_lazy()
    H2->>TLS: Establish TLS 1.3 mTLS connection
    TLS->>SH: Flight 1: ClientHello
    SH-->>TLS: Flight 2: ServerHello, EncryptedExtensions,<br/>CertificateRequest, ServerCert, CertVerify, ServerFinished

    Note over TLS: TLS 1.3 handshake is complete on client side (1-RTT)
    TLS->>TCP: Write ClientCert + CertVerify + ClientFinished (~900 B)
    TLS-->>H2: TlsStream ready

    Note over H2: Does NOT wait for server HTTP/2 SETTINGS (RFC 9113 §3.4)<br/>Default H2 initial window = 65,535 B
    H2->>TLS: Write H2 preface + SETTINGS + HEADERS + 64 KiB DATA
    TLS->>TCP: Write encrypted TLS 1.3 ApplicationData records (~64 KiB)

    TCP->>SH: Single recvmsg() delivers ~33-64 KiB:<br/>[ClientCert + CertVerify + ClientFinished || H2 preface + HEADERS + DATA]

    rect rgb(255, 235, 235)
        Note over SH,BIO: Bug inside ssl_handshaker_next_impl() while-loop
        SH->>BIO: Iter 1: BIO_write(first 17 KiB) -> 17,408 B written
        SH->>BIO: SSL_do_handshake() consumes ~900 B ClientFinished<br/>SSL_is_init_finished() == true! (~16.5 KiB H2 DATA left in BIO)
        Note over SH: Loop does NOT check ssl_handshaker_get_result() != IN_PROGRESS!
        SH->>BIO: Iter 2: BIO_write(next chunk) -> fills remaining ~900 B of BIO
        SH->>BIO: SSL_do_handshake() -> already finished, returns TSI_OK without draining BIO
        SH->>BIO: Iter 3: BIO_write(remaining bytes) -> returns -1 (BIO_should_retry)!
        SH-->>App: LOG(ERROR) "Could not write to memory BIO." -> TSI_INTERNAL_ERROR -> RST/EOF
    end
```

### 2. C++ gRPC Client -> C++ gRPC Server (SUCCEEDS for the exact same payloads)

The C++ gRPC client uses `SecurityHandshaker` + `Chttp2Connector`, which
strictly separates the TLS handshake, the initial HTTP/2 `SETTINGS` exchange,
and application RPC transmission.

```mermaid
sequenceDiagram
    autonumber
    participant App as C++ App (WordCountService::Stub)
    participant Sub as ClientChannel / Subchannel
    participant Conn as Chttp2Connector
    participant SHC as Client SecurityHandshaker
    participant SHS as Server SecurityHandshaker (17 KiB BIO)
    participant SrvH2 as Server chttp2_transport

    App->>Sub: CountWords(64 KiB text) on fresh channel
    Note over Sub: RPC queued while Subchannel is CONNECTING
    Sub->>Conn: Connect()
    Conn->>SHC: DoHandshake()
    SHC->>SHS: Flight 1: ClientHello
    SHS-->>SHC: Flight 2: ServerHello ... CertificateRequest ... ServerFinished

    Note over SHC: Writes ONLY ClientFinished flight and waits for write callback
    SHC->>SHS: ClientCert + CertVerify + ClientFinished (~900 B)
    SHC->>Conn: OnHandshakeDone() (after write completes + CheckPeerLocked)

    Conn->>SrvH2: Send ONLY H2 preface (24 B) + local SETTINGS (~36 B)
    Note over Conn: Chttp2Connector does NOT notify Subchannel READY yet!<br/>Waits in OnReceiveSettings() for server SETTINGS frame.

    Note over SHS: Even if ClientFinished (~900 B) + H2 preface/SETTINGS (~60 B)<br/>coalesce in one recv(), total is ~1 KiB (well below 17 KiB BIO)
    SHS->>SrvH2: Handshake succeeds! Switch to grpc_secure_endpoint (frame protector)
    SrvH2-->>Conn: Server HTTP/2 SETTINGS frame

    Conn->>Sub: OnReceiveSettings() -> Subchannel transitions to READY
    Sub->>SrvH2: Flush queued RPC: HEADERS + 64 KiB DATA (over grpc_secure_endpoint)
    SrvH2-->>App: WordCountReply(word_count=10922) -> OK
```

---

## Why It Works for C++ gRPC Client, But Fails for Rust `tonic` Client

| Stage / Behavior | C++ gRPC Client (`Chttp2Connector`) | Rust `tonic` Client (`hyper` + `h2` + `tokio-rustls`) |
| --- | --- | --- |
| **TLS 1.3 ClientFinished flush** | `SecurityHandshaker::OnHandshakeNextDoneLocked()` (`src/core/handshaker/security/security_handshaker.cc`) writes `ClientFinished` alone via `grpc_endpoint_write()` and waits for the async write completion callback + `CheckPeerLocked()` before constructing the HTTP/2 transport. | `tokio_rustls::TlsConnector::connect()` completes immediately upon writing `ClientFinished` and hands the `TlsStream` directly to `hyper`/`h2` on the same Tokio runtime. |
| **Waiting for server HTTP/2 `SETTINGS`** | **Yes (blocks RPCs).** `Chttp2Connector::OnHandshakeDone()` (`src/core/ext/transport/chttp2/client/chttp2_connector.cc`) creates `chttp2_transport` (which writes only the 24-byte HTTP/2 preface + ~36-byte `SETTINGS` frame) and **does not invoke `notify_` to mark the subchannel `READY` until `Chttp2Connector::OnReceiveSettings()` fires** upon receiving the server's `SETTINGS` frame. | **No (pipelines immediately).** Valid per RFC 9113 §3.4: `hyper`/`h2` immediately writes the HTTP/2 preface, `SETTINGS`, request `HEADERS`, and up to 65,535 bytes of `DATA` frames without waiting for the server's `SETTINGS` frame. |
| **Max bytes on wire while server is still in `SecurityHandshaker`** | `ClientCert + CertVerify + ClientFinished` (~900 B) + HTTP/2 preface & `SETTINGS` (~60 B) ≈ **~1 KiB** (`<< 17 KiB`). Application RPC `DATA` is never sent until the server has already finished TLS 1.3 and sent its own `SETTINGS` frame. | `ClientCert + CertVerify + ClientFinished` (~900 B) + HTTP/2 preface & `SETTINGS` + `HEADERS` + up to **64 KiB of RPC `DATA`** (`>> 17 KiB`). |
| **Server read during handshake** | Always fits inside BoringSSL's 17 KiB BIO pair -> handshake always succeeds; large RPC payloads arrive later on `grpc_secure_endpoint` (`tsi_frame_protector`). | When `ClientFinished` + `> 17 KiB` of pipelined HTTP/2 `DATA` land in one `recvmsg()` (under concurrent bursts/load, TCP GRO, proxies, or tunnels), `ssl_handshaker_next_impl()` overflows the 17 KiB BIO pair -> **`Could not write to memory BIO.`** |

> **Why `tcp_read_chunk_size=32768` is set on the server:**
> In `src/core/lib/event_engine/posix_engine/posix_endpoint.cc`,
> `PosixEndpointImpl::MaybeMakeReadSlices()` allocates an 8 KiB read slice when
> `tcp_read_chunk_size < 12288` (the default is 8192 bytes, which caps each
> initial handshake `recvmsg()` below the 17 KiB BIO capacity), and allocates a
> 64 KiB read slice when `tcp_read_chunk_size >= 12288`. Setting
> `GRPC_ARG_TCP_READ_CHUNK_SIZE=32768` (a standard server tuning option, or
> equivalently using a custom `EventEngine::Endpoint` / tunnel or large multi-cert
> client chain that doubles `target_length_`) allows a single handshake `recvmsg()`
> to deliver >17 KiB.

---

## Components

- **Proto**: `proto/word_count.proto` (`WordCountService.CountWords`)
- **Self-signed mTLS certs**: `certs/` (ECDSA P-256 CA + server + client certs;
  regenerate via `./certs/generate_certs.sh`)
- **C++ gRPC server**: `cpp_server/server.cc` (built against `//:grpc++` on
  `master` via Bazel, enforcing mTLS and TLS 1.3 only via
  `TlsServerCredentialsOptions`)
- **Alternative C++ gRPC client (control)**: `cpp_client/client.cc` (built
  against `//:grpc++`, mTLS + TLS 1.3 only, `GRPC_ARG_USE_LOCAL_SUBCHANNEL_POOL=1`
  so every burst RPC opens a fresh TCP + TLS 1.3 connection)
- **Rust gRPC client (repro)**: `rust_client/` using the latest released crates:
  - `tonic` `0.14.9` / `tonic-prost` `0.14.9` / `tonic-prost-build` `0.14.9`
  - `prost` `0.14.6`
  - `tokio` `1.54.1`
  - `rustls` `0.23.46` / `tokio-rustls` `0.26.6` / `rustls-pki-types` `1.16.0`

---

## Running the Reproduction

```bash
./repro/tsi_bio_mtls/run_repro.sh
```

The script builds all three binaries, starts the C++ mTLS TLS 1.3 server, and
runs both clients against the **same** server instance:

1. **Step 1 — Alternative C++ client** (`word_count_cpp_client`):
   - Phase 1 (reused channel, `64 B .. 64 KiB`): 7/7 OK
   - Phase 2 (24 concurrent fresh connections per size, `1 KiB .. 64 KiB`): 144/144 OK, **0 failed**
   - Phase 3 (fresh connection sweep, `64 B .. 64 KiB`): 7/7 OK, **0 failed**
   - Server `Could not write to memory BIO.` errors: **0**
2. **Step 2 — Rust `tonic` client** (`word_count_client`):
   - Phase 1 (reused standard `tonic` mTLS channel, `64 B .. 64 KiB`): 7/7 OK
   - Phase 2 (100% vanilla `tonic` `ClientTlsConfig` + `connect_lazy()` bursts, 24 concurrent connections per size):
     - `1 KiB`, `8 KiB`, `14 KiB`: 24/24 OK, 0 failed
     - `24 KiB`, `32 KiB`, `64 KiB`: fails with `Unknown: transport error` and `Could not write to memory BIO.` on the server
   - Phase 3 (deterministic TLS 1.3-only `rustls` pipelined sweep, single request per size):
     - `64 B`, `1 KiB`, `8 KiB`, `14 KiB`: OK
     - `20 KiB`, `32 KiB`, `64 KiB`: fails deterministically with `Could not write to memory BIO.` on the server

---

## Verifying with `grpc/grpc-rust#3079` (`initial_max_send_streams(0)`)

To verify the Rust client-side fix from
[grpc/grpc-rust#3079](https://github.com/grpc/grpc-rust/pull/3079) against the
unpatched C++ server without modifying this repository:

```bash
./repro/tsi_bio_mtls/run_repro_with_grpc_rust_pr3079.sh
```

The script fetches `refs/pull/3079/head` from `grpc/grpc-rust` into a temporary
directory, patches `tonic` via `[patch.crates-io]` on a temporary copy of
`rust_client/`, and runs all three clients against the same unpatched C++ server:

1. **Step 1 — Alternative C++ client (control):** 0 BIO errors.
2. **Step 2 — Baseline Rust client (released `tonic 0.14.9`):** reproduces
   `Could not write to memory BIO.` errors.
3. **Step 3 — Patched Rust client (`grpc/grpc-rust#3079`):** 0 BIO errors across
   all reused, 24-way concurrent fresh-connection bursts (`1–64 KiB`), and
   deterministic coalesced sweeps (`64 B–64 KiB`).

Set `GRPC_RUST_LOCAL_DIR=/path/to/grpc-rust` to test a local checkout instead of
fetching from GitHub.

---

## Invoking the Server Manually with `grpc_cli`

Start the server standalone from the repository root:

```bash
bazel build //repro/tsi_bio_mtls:word_count_server
./bazel-bin/repro/tsi_bio_mtls/word_count_server \
  --port=50051 \
  --certs_dir=repro/tsi_bio_mtls/certs
```

Then invoke `wordcount.WordCountService.CountWords` with `grpc_cli` using the self-signed CA and mTLS client cert/key:

```bash
GRPC_DEFAULT_SSL_ROOTS_FILE_PATH=repro/tsi_bio_mtls/certs/ca.crt \
grpc_cli call 127.0.0.1:50051 wordcount.WordCountService.CountWords 'text: "hello world from grpc_cli"' \
  --proto_path=repro/tsi_bio_mtls/proto \
  --protofiles=word_count.proto \
  --noremotedb \
  --channel_creds_type=ssl \
  --ssl_client_cert=repro/tsi_bio_mtls/certs/client.crt \
  --ssl_client_key=repro/tsi_bio_mtls/certs/client.key \
  --ssl_target=localhost
```
