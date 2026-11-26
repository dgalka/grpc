#include <grpcpp/grpcpp.h>
#include <grpcpp/security/credentials.h>
#include <grpcpp/security/tls_certificate_provider.h>
#include <grpcpp/security/tls_credentials_options.h>

#include <cstdint>
#include <fstream>
#include <future>
#include <iomanip>
#include <iostream>
#include <memory>
#include <sstream>
#include <string>
#include <vector>

#include "repro/tsi_bio_mtls/proto/word_count.grpc.pb.h"
#include "absl/flags/flag.h"
#include "absl/flags/parse.h"
#include "absl/log/globals.h"
#include "absl/log/initialize.h"
#include "absl/log/log.h"
#include "absl/strings/str_format.h"

ABSL_FLAG(std::string, target, "localhost:50051",
          "Target address of the WordCount mTLS server.");
ABSL_FLAG(std::string, certs_dir, "repro/tsi_bio_mtls/certs",
          "Directory containing ca.crt, client.crt, and client.key.");

namespace {

std::string LoadFileOrDie(const std::string& path) {
  std::ifstream ifs(path);
  if (!ifs.is_open()) {
    LOG(FATAL) << "Failed to open file: " << path;
  }
  std::ostringstream oss;
  oss << ifs.rdbuf();
  return oss.str();
}

struct TextPayload {
  std::string text;
  uint64_t expected_words;
};

TextPayload BuildTextPayload(size_t target_bytes) {
  static constexpr char kWord[] = "hello ";
  static constexpr size_t kWordLen = sizeof(kWord) - 1;
  std::string text;
  text.reserve(target_bytes + kWordLen);
  uint64_t words = 0;
  while (text.size() + kWordLen <= target_bytes) {
    text.append(kWord, kWordLen);
    ++words;
  }
  if (text.empty()) {
    text = "hi";
    words = 1;
  }
  return {std::move(text), words};
}

std::shared_ptr<grpc::ChannelCredentials> BuildMtlsTls13Credentials(
    const std::string& certs_dir) {
  const std::string ca_cert = LoadFileOrDie(certs_dir + "/ca.crt");
  const std::string client_cert = LoadFileOrDie(certs_dir + "/client.crt");
  const std::string client_key = LoadFileOrDie(certs_dir + "/client.key");

  auto root_provider =
      std::make_shared<grpc::experimental::InMemoryCertificateProvider>();
  auto root_status = root_provider->UpdateRoot(ca_cert);
  if (!root_status.ok()) {
    LOG(FATAL) << "Failed to load CA root cert: " << root_status;
  }

  auto identity_provider =
      std::make_shared<grpc::experimental::InMemoryCertificateProvider>();
  auto id_status = identity_provider->UpdateIdentityKeyCertPair(
      std::vector<grpc::experimental::IdentityKeyOrSignerCertPair>{
          {client_key, client_cert}});
  if (!id_status.ok()) {
    LOG(FATAL) << "Failed to load client identity cert/key: " << id_status;
  }

  grpc::experimental::TlsChannelCredentialsOptions options;
  options.set_root_certificate_provider(root_provider);
  options.set_identity_certificate_provider(identity_provider);
  options.set_min_tls_version(TLS1_3);
  options.set_max_tls_version(TLS1_3);
  return grpc::experimental::TlsCredentials(options);
}

std::shared_ptr<grpc::Channel> CreateFreshChannel(
    const std::string& target,
    const std::shared_ptr<grpc::ChannelCredentials>& creds) {
  grpc::ChannelArguments args;
  // Disable global subchannel sharing so every channel establishes a brand-new
  // TCP + mTLS TLS 1.3 connection (matching the Rust client's connect_lazy()
  // per-request bursts).
  args.SetInt(GRPC_ARG_USE_LOCAL_SUBCHANNEL_POOL, 1);
  args.SetSslTargetNameOverride("localhost");
  return grpc::CreateCustomChannel(target, creds, args);
}

struct RpcResult {
  bool ok = false;
  uint64_t words = 0;
  uint64_t expected_words = 0;
  std::string error;
};

RpcResult SendCountWords(const std::shared_ptr<grpc::Channel>& channel,
                         size_t payload_bytes) {
  auto payload = BuildTextPayload(payload_bytes);
  wordcount::WordCountRequest req;
  req.set_text(std::move(payload.text));
  wordcount::WordCountReply reply;

  grpc::ClientContext ctx;
  ctx.set_deadline(std::chrono::system_clock::now() + std::chrono::seconds(10));

  auto stub = wordcount::WordCountService::NewStub(channel);
  grpc::Status status = stub->CountWords(&ctx, req, &reply);
  if (!status.ok()) {
    return {
        false, 0, payload.expected_words,
        absl::StrFormat("code=%d: %s", static_cast<int>(status.error_code()),
                        status.error_message())};
  }
  if (reply.word_count() != payload.expected_words) {
    return {false, reply.word_count(), payload.expected_words,
            absl::StrFormat("word count mismatch: got %u, expected %u",
                            reply.word_count(), payload.expected_words)};
  }
  return {true, reply.word_count(), payload.expected_words, ""};
}

}  // namespace

int main(int argc, char** argv) {
  absl::ParseCommandLine(argc, argv);
  absl::InitializeLog();
  absl::SetStderrThreshold(absl::LogSeverityAtLeast::kWarning);

  const std::string target = absl::GetFlag(FLAGS_target);
  const std::string certs_dir = absl::GetFlag(FLAGS_certs_dir);
  auto creds = BuildMtlsTls13Credentials(certs_dir);

  std::cout << "C++ gRPC client -> C++ mTLS TLS 1.3 server at " << target
            << "\n";

  const std::vector<size_t> sizes = {64,        1024,      8 * 1024, 14 * 1024,
                                     20 * 1024, 32 * 1024, 64 * 1024};

  // Phase 1: Reused C++ mTLS TLS 1.3 channel across payload sizes.
  std::cout << "\n=== Phase 1 (C++): Reused mTLS TLS 1.3 channel (64 B .. 64 "
               "KiB) ===\n";
  auto reused_channel = CreateFreshChannel(target, creds);
  for (size_t size : sizes) {
    RpcResult res = SendCountWords(reused_channel, size);
    if (res.ok) {
      std::cout << "  [cpp reused] payload=" << std::setw(6) << size
                << " B -> OK (words=" << res.words
                << ", expected=" << res.expected_words << ")\n";
    } else {
      std::cout << "  [cpp reused] payload=" << std::setw(6) << size
                << " B -> FAILED (" << res.error << ")\n";
    }
  }

  // Phase 2: Concurrent bursts of 24 fresh C++ mTLS TLS 1.3 connections per
  // payload size (exact mirror of Rust Phase 2).
  std::cout
      << "\n=== Phase 2 (C++): Concurrent bursts of 24 fresh mTLS TLS 1.3 "
         "channels ===\n";
  const std::vector<size_t> burst_sizes = {1024,      8 * 1024,  14 * 1024,
                                           24 * 1024, 32 * 1024, 64 * 1024};
  constexpr size_t kConcurrency = 24;
  size_t phase2_failures = 0;

  for (size_t size : burst_sizes) {
    std::vector<std::future<RpcResult>> futures;
    futures.reserve(kConcurrency);
    for (size_t i = 0; i < kConcurrency; ++i) {
      futures.push_back(std::async(std::launch::async, [&]() {
        auto fresh_channel = CreateFreshChannel(target, creds);
        return SendCountWords(fresh_channel, size);
      }));
    }

    size_t ok_count = 0;
    size_t failed_count = 0;
    std::string sample_err;
    for (auto& fut : futures) {
      RpcResult res = fut.get();
      if (res.ok) {
        ++ok_count;
      } else {
        ++failed_count;
        if (sample_err.empty()) sample_err = res.error;
      }
    }
    phase2_failures += failed_count;
    std::cout << "  [cpp burst ] payload=" << std::setw(6) << size << " B -> "
              << std::setw(2) << ok_count << "/" << kConcurrency << " OK, "
              << std::setw(2) << failed_count << "/" << kConcurrency
              << " FAILED";
    if (!sample_err.empty()) {
      std::cout << " (e.g. " << sample_err << ")";
    }
    std::cout << "\n";
  }

  // Phase 3: Fresh C++ mTLS TLS 1.3 channel sweep (single request per size).
  std::cout << "\n=== Phase 3 (C++): Fresh mTLS TLS 1.3 channel sweep "
               "(single request per size) ===\n";
  size_t phase3_failures = 0;
  for (size_t size : sizes) {
    auto fresh_channel = CreateFreshChannel(target, creds);
    RpcResult res = SendCountWords(fresh_channel, size);
    if (res.ok) {
      std::cout << "  [cpp fresh ] payload=" << std::setw(6) << size
                << " B -> OK     (words=" << res.words
                << ", expected=" << res.expected_words << ")\n";
    } else {
      ++phase3_failures;
      std::cout << "  [cpp fresh ] payload=" << std::setw(6) << size
                << " B -> FAILED (" << res.error << ")\n";
    }
  }

  std::cout << "\nC++ client summary: Phase 2 failures = " << phase2_failures
            << ", Phase 3 failures = " << phase3_failures << "\n";
  return (phase2_failures == 0 && phase3_failures == 0) ? 0 : 1;
}
