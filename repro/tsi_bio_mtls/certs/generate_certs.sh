#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "${SCRIPT_DIR}"

rm -f ca.key ca.crt ca.srl server.key server.csr server.crt server.ext \
      client.key client.csr client.crt client.ext

# 1. Self-signed root CA (ECDSA P-256, X.509 v3)
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out ca.key
openssl req -x509 -new -nodes -key ca.key -sha256 -days 3650 \
  -subj "/CN=WordCount Test Root CA" \
  -addext "basicConstraints=critical,CA:TRUE" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -out ca.crt

# 2. Server certificate signed by CA (SAN: DNS:localhost, IP:127.0.0.1)
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out server.key
openssl req -new -key server.key -subj "/CN=localhost" -out server.csr
cat > server.ext <<'EOF'
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
EOF
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -out server.crt -days 3650 -sha256 -extfile server.ext

# 3. Client certificate signed by CA (for mTLS)
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:prime256v1 -out client.key
openssl req -new -key client.key -subj "/CN=rust-word-count-client" -out client.csr
cat > client.ext <<'EOF'
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=clientAuth
subjectAltName=DNS:rust-word-count-client
EOF
openssl x509 -req -in client.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -out client.crt -days 3650 -sha256 -extfile client.ext

rm -f ca.srl server.csr server.ext client.csr client.ext
echo "Generated mTLS certificates in ${SCRIPT_DIR}"
