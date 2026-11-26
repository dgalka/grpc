#include <grpcpp/grpcpp.h>
#include <grpcpp/security/server_credentials.h>
#include <grpcpp/security/tls_certificate_provider.h>
#include <grpcpp/security/tls_credentials_options.h>

#include <cctype>
#include <cstdint>
#include <fstream>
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

ABSL_FLAG(uint16_t, port, 50051, "Port for the WordCount mTLS server.");
ABSL_FLAG(std::string, certs_dir, "repro/tsi_bio_mtls/certs",
          "Directory containing ca.crt, server.crt, and server.key.");
// PosixEndpointImpl::MaybeMakeReadSlices() allocates 64 KiB read slices when
// tcp_read_chunk_size >= 12288 (otherwise 8 KiB, which stays below BoringSSL's
// 17 KiB BIO pair capacity). Setting 32 KiB allows a single handshake recv() to
// deliver ClientFinished + >17 KiB of pipelined TLS 1.3 application data.
ABSL_FLAG(int, tcp_read_chunk_size, 32768,
          "GRPC_ARG_TCP_READ_CHUNK_SIZE in bytes (0 = gRPC default 8192).");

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

uint64_t CountWordsInText(const std::string& text) {
  uint64_t count = 0;
  bool in_word = false;
  for (unsigned char c : text) {
    if (std::isspace(c)) {
      in_word = false;
    } else if (!in_word) {
      in_word = true;
      ++count;
    }
  }
  return count;
}

class WordCountServiceImpl final
    : public wordcount::WordCountService::CallbackService {
  grpc::ServerUnaryReactor* CountWords(
      grpc::CallbackServerContext* context,
      const wordcount::WordCountRequest* request,
      wordcount::WordCountReply* reply) override {
    const uint64_t words = CountWordsInText(request->text());
    reply->set_word_count(words);
    reply->set_byte_length(request->text().size());

    std::string peer_id = "<unknown>";
    auto auth_ctx = context->auth_context();
    if (auth_ctx != nullptr) {
      auto props =
          auth_ctx->FindPropertyValues("x509_subject_alternative_name");
      if (!props.empty()) {
        peer_id = std::string(props.front().data(), props.front().size());
      } else {
        auto cn = auth_ctx->FindPropertyValues("x509_common_name");
        if (!cn.empty()) {
          peer_id = std::string(cn.front().data(), cn.front().size());
        }
      }
    }

    LOG(INFO) << "CountWords OK: peer=" << peer_id
              << " bytes=" << request->text().size() << " words=" << words;

    grpc::ServerUnaryReactor* reactor = context->DefaultReactor();
    reactor->Finish(grpc::Status::OK);
    return reactor;
  }
};

void RunServer(uint16_t port, const std::string& certs_dir,
               int tcp_read_chunk_size) {
  const std::string ca_cert = LoadFileOrDie(certs_dir + "/ca.crt");
  const std::string server_cert = LoadFileOrDie(certs_dir + "/server.crt");
  const std::string server_key = LoadFileOrDie(certs_dir + "/server.key");

  auto identity_provider =
      std::make_shared<grpc::experimental::InMemoryCertificateProvider>();
  auto id_status = identity_provider->UpdateIdentityKeyCertPair(
      std::vector<grpc::experimental::IdentityKeyOrSignerCertPair>{
          {server_key, server_cert}});
  if (!id_status.ok()) {
    LOG(FATAL) << "Failed to load server identity cert/key: " << id_status;
  }

  auto root_provider =
      std::make_shared<grpc::experimental::InMemoryCertificateProvider>();
  auto root_status = root_provider->UpdateRoot(ca_cert);
  if (!root_status.ok()) {
    LOG(FATAL) << "Failed to load CA root cert: " << root_status;
  }

  auto tls_options = grpc::experimental::TlsServerCredentialsOptions::Create(
      identity_provider);
  if (!tls_options.ok()) {
    LOG(FATAL) << "Failed to create TlsServerCredentialsOptions: "
               << tls_options.status();
  }
  tls_options->set_root_certificate_provider(root_provider);
  tls_options->set_cert_request_type(
      GRPC_SSL_REQUEST_AND_REQUIRE_CLIENT_CERTIFICATE_AND_VERIFY);
  tls_options->set_min_tls_version(TLS1_3);
  tls_options->set_max_tls_version(TLS1_3);

  std::string server_address = absl::StrFormat("127.0.0.1:%d", port);
  WordCountServiceImpl service;
  grpc::ServerBuilder builder;
  if (tcp_read_chunk_size > 0) {
    builder.AddChannelArgument(GRPC_ARG_TCP_READ_CHUNK_SIZE,
                               tcp_read_chunk_size);
  }
  builder.AddListeningPort(
      server_address, grpc::experimental::TlsServerCredentials(*tls_options));
  builder.RegisterService(&service);

  std::unique_ptr<grpc::Server> server(builder.BuildAndStart());
  if (server == nullptr) {
    LOG(FATAL) << "Failed to start server on " << server_address;
  }
  LOG(INFO) << "WordCount C++ gRPC server listening on " << server_address
            << " (mTLS, TLS 1.3 only, tcp_read_chunk_size="
            << (tcp_read_chunk_size > 0 ? std::to_string(tcp_read_chunk_size)
                                        : "default(8192)")
            << ")";
  server->Wait();
}

}  // namespace

int main(int argc, char** argv) {
  absl::ParseCommandLine(argc, argv);
  absl::InitializeLog();
  absl::SetStderrThreshold(absl::LogSeverityAtLeast::kInfo);
  RunServer(absl::GetFlag(FLAGS_port), absl::GetFlag(FLAGS_certs_dir),
            absl::GetFlag(FLAGS_tcp_read_chunk_size));
  return 0;
}
