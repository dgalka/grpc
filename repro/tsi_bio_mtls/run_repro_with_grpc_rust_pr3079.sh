#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
REPRO_DIR="${REPO_ROOT}/repro/tsi_bio_mtls"
PORT="${PORT:-50051}"
TCP_READ_CHUNK_SIZE="${TCP_READ_CHUNK_SIZE:-32768}"
GRPC_RUST_REPO="${GRPC_RUST_REPO:-https://github.com/grpc/grpc-rust.git}"
GRPC_RUST_PR="${GRPC_RUST_PR:-3079}"
GRPC_RUST_LOCAL_DIR="${GRPC_RUST_LOCAL_DIR:-}"

cd "${REPO_ROOT}"

# Ensure self-signed mTLS certificates exist.
if [[ ! -f "${REPRO_DIR}/certs/ca.crt" || ! -f "${REPRO_DIR}/certs/server.crt" || ! -f "${REPRO_DIR}/certs/client.crt" ]]; then
  "${REPRO_DIR}/certs/generate_certs.sh"
fi

# Build C++ gRPC server and C++ client (auto-select clang-19 if 'clang' is not on PATH).
BAZEL_CC_FLAGS=()
if ! command -v clang >/dev/null 2>&1 && [[ -x /usr/lib/llvm-19/bin/clang ]]; then
  BAZEL_CC_FLAGS=(
    "--client_env=CC=/usr/lib/llvm-19/bin/clang"
    "--repo_env=CC=/usr/lib/llvm-19/bin/clang"
  )
fi

WORK_DIR="$(mktemp -d)"
SERVER_LOG="${WORK_DIR}/server.log"
SERVER_PID=""
cleanup() {
  if [[ -n "${SERVER_PID}" ]]; then
    kill "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

if [[ -n "${GRPC_RUST_LOCAL_DIR}" ]]; then
  GRPC_RUST_DIR="${GRPC_RUST_LOCAL_DIR}"
  echo "==> Using local grpc-rust checkout at ${GRPC_RUST_DIR}"
else
  GRPC_RUST_DIR="${WORK_DIR}/grpc-rust"
  echo "==> Fetching grpc/grpc-rust PR #${GRPC_RUST_PR} from ${GRPC_RUST_REPO}..."
  git init -q "${GRPC_RUST_DIR}"
  git -C "${GRPC_RUST_DIR}" fetch --depth 1 "${GRPC_RUST_REPO}" "refs/pull/${GRPC_RUST_PR}/head"
  git -C "${GRPC_RUST_DIR}" checkout -q FETCH_HEAD
fi
GRPC_RUST_COMMIT="$(git -C "${GRPC_RUST_DIR}" rev-parse --short HEAD)"
echo "==> grpc-rust PR #${GRPC_RUST_PR} checked out at commit ${GRPC_RUST_COMMIT}"

# Stage an isolated copy of rust_client with [patch.crates-io] pointing to the
# PR #3079 tonic crate so the repro repository stays clean.
PATCHED_REPRO_DIR="${WORK_DIR}/repro"
mkdir -p "${PATCHED_REPRO_DIR}/proto" "${PATCHED_REPRO_DIR}/rust_client"
cp "${REPRO_DIR}/proto/word_count.proto" "${PATCHED_REPRO_DIR}/proto/"
cp "${REPRO_DIR}/rust_client/Cargo.toml" \
   "${REPRO_DIR}/rust_client/Cargo.lock" \
   "${REPRO_DIR}/rust_client/build.rs" \
   "${PATCHED_REPRO_DIR}/rust_client/"
cp -r "${REPRO_DIR}/rust_client/src" "${PATCHED_REPRO_DIR}/rust_client/"

cat >> "${PATCHED_REPRO_DIR}/rust_client/Cargo.toml" << EOF

[patch.crates-io]
tonic = { path = "${GRPC_RUST_DIR}/tonic" }
EOF

echo "==> Building C++ WordCount gRPC server and alternative C++ client..."
bazel build "${BAZEL_CC_FLAGS[@]}" \
  //repro/tsi_bio_mtls:word_count_server \
  //repro/tsi_bio_mtls:word_count_cpp_client

echo "==> Building baseline Rust WordCount gRPC client (unpatched tonic 0.14.9)..."
cargo build --manifest-path "${REPRO_DIR}/rust_client/Cargo.toml"

echo "==> Building patched Rust WordCount gRPC client (grpc/grpc-rust#${GRPC_RUST_PR} @ ${GRPC_RUST_COMMIT})..."
cargo build --manifest-path "${PATCHED_REPRO_DIR}/rust_client/Cargo.toml"

echo "==> Starting C++ mTLS TLS 1.3 WordCount server on 127.0.0.1:${PORT}..."
"${REPO_ROOT}/bazel-bin/repro/tsi_bio_mtls/word_count_server" \
  --port="${PORT}" \
  --certs_dir="${REPRO_DIR}/certs" \
  --tcp_read_chunk_size="${TCP_READ_CHUNK_SIZE}" \
  >"${SERVER_LOG}" 2>&1 &
SERVER_PID=$!

# Wait until server prints listening message.
for _ in $(seq 1 50); do
  if grep -q "listening on" "${SERVER_LOG}" 2>/dev/null; then
    break
  fi
  sleep 0.1
done
head -n 1 "${SERVER_LOG}" || true

echo
echo "================================================================================"
echo "==> Step 1: Running alternative C++ mTLS TLS 1.3 WordCount client (control)"
echo "================================================================================"
"${REPO_ROOT}/bazel-bin/repro/tsi_bio_mtls/word_count_cpp_client" \
  --target="127.0.0.1:${PORT}" \
  --certs_dir="${REPRO_DIR}/certs"

sleep 0.2
CPP_BIO_ERR_COUNT="$(grep -c "Could not write to memory BIO." "${SERVER_LOG}" || true)"
echo "Server 'Could not write to memory BIO.' errors after C++ client: ${CPP_BIO_ERR_COUNT}"

echo
echo "================================================================================"
echo "==> Step 2: Running baseline Rust client (unpatched tonic 0.14.9 — reproduces bug)"
echo "================================================================================"
"${REPRO_DIR}/rust_client/target/debug/word_count_client" \
  "127.0.0.1:${PORT}" \
  "${REPRO_DIR}/certs"

sleep 0.3
AFTER_BASELINE_ERR_COUNT="$(grep -c "Could not write to memory BIO." "${SERVER_LOG}" || true)"
BASELINE_RUST_BIO_ERR_COUNT="$((AFTER_BASELINE_ERR_COUNT - CPP_BIO_ERR_COUNT))"

echo
echo "================================================================================"
echo "==> Step 3: Running patched Rust client (grpc/grpc-rust#${GRPC_RUST_PR} @ ${GRPC_RUST_COMMIT})"
echo "================================================================================"
"${PATCHED_REPRO_DIR}/rust_client/target/debug/word_count_client" \
  "127.0.0.1:${PORT}" \
  "${REPRO_DIR}/certs"

sleep 0.3
TOTAL_BIO_ERR_COUNT="$(grep -c "Could not write to memory BIO." "${SERVER_LOG}" || true)"
PATCHED_RUST_BIO_ERR_COUNT="$((TOTAL_BIO_ERR_COUNT - AFTER_BASELINE_ERR_COUNT))"

echo
echo "=== C++ Server Log Summary ==="
echo "Errors from C++ control client                       : ${CPP_BIO_ERR_COUNT}"
echo "Errors from baseline Rust client (tonic 0.14.9)      : ${BASELINE_RUST_BIO_ERR_COUNT}"
echo "Errors from patched Rust client (grpc-rust#${GRPC_RUST_PR})     : ${PATCHED_RUST_BIO_ERR_COUNT}"
if [[ "${TOTAL_BIO_ERR_COUNT}" -gt 0 ]]; then
  echo "Sample server log lines (from baseline unpatched Rust client):"
  grep "Could not write to memory BIO." "${SERVER_LOG}" | head -n 10
fi

if [[ "${CPP_BIO_ERR_COUNT}" -ne 0 || "${PATCHED_RUST_BIO_ERR_COUNT}" -ne 0 ]]; then
  echo "FAIL: expected 0 server BIO errors for C++ control and grpc-rust#${GRPC_RUST_PR} Rust client" >&2
  exit 1
fi
