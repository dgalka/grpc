#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
REPRO_DIR="${REPO_ROOT}/repro/tsi_bio_mtls"
PORT="${PORT:-50051}"
TCP_READ_CHUNK_SIZE="${TCP_READ_CHUNK_SIZE:-32768}"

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

echo "==> Building C++ WordCount gRPC server and alternative C++ client..."
bazel build "${BAZEL_CC_FLAGS[@]}" \
  //repro/tsi_bio_mtls:word_count_server \
  //repro/tsi_bio_mtls:word_count_cpp_client

echo "==> Building Rust WordCount gRPC client..."
cargo build --manifest-path "${REPRO_DIR}/rust_client/Cargo.toml"

SERVER_LOG="$(mktemp)"
cleanup() {
  if [[ -n "${SERVER_PID:-}" ]]; then
    kill "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
  rm -f "${SERVER_LOG}"
}
trap cleanup EXIT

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
echo "==> Step 2: Running Rust mTLS TLS 1.3 WordCount client (reproduces bug)"
echo "================================================================================"
"${REPRO_DIR}/rust_client/target/debug/word_count_client" \
  "127.0.0.1:${PORT}" \
  "${REPRO_DIR}/certs"

sleep 0.3
TOTAL_BIO_ERR_COUNT="$(grep -c "Could not write to memory BIO." "${SERVER_LOG}" || true)"
RUST_BIO_ERR_COUNT="$((TOTAL_BIO_ERR_COUNT - CPP_BIO_ERR_COUNT))"

echo
echo "=== C++ Server Log Summary ==="
echo "Errors from C++ client : ${CPP_BIO_ERR_COUNT}"
echo "Errors from Rust client: ${RUST_BIO_ERR_COUNT}"
if [[ "${TOTAL_BIO_ERR_COUNT}" -gt 0 ]]; then
  echo "Sample server log lines:"
  grep "Could not write to memory BIO." "${SERVER_LOG}" | head -n 10
fi
