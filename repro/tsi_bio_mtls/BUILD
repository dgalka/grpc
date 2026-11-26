load("@com_google_protobuf//bazel:cc_proto_library.bzl", "cc_proto_library")
load("@rules_cc//cc:cc_binary.bzl", "cc_binary")
load("@rules_proto//proto:defs.bzl", "proto_library")
load("//bazel:cc_grpc_library.bzl", "cc_grpc_library")

licenses(["notice"])

proto_library(
    name = "word_count_proto",
    srcs = ["proto/word_count.proto"],
)

cc_proto_library(
    name = "word_count_cc_proto",
    deps = [":word_count_proto"],
)

cc_grpc_library(
    name = "word_count_cc_grpc",
    srcs = [":word_count_proto"],
    grpc_only = True,
    deps = [":word_count_cc_proto"],
)

cc_binary(
    name = "word_count_server",
    srcs = ["cpp_server/server.cc"],
    data = [
        "certs/ca.crt",
        "certs/server.crt",
        "certs/server.key",
    ],
    deps = [
        ":word_count_cc_grpc",
        "//:grpc++",
        "@com_google_absl//absl/flags:flag",
        "@com_google_absl//absl/flags:parse",
        "@com_google_absl//absl/log",
        "@com_google_absl//absl/log:globals",
        "@com_google_absl//absl/log:initialize",
        "@com_google_absl//absl/strings:str_format",
    ],
)

cc_binary(
    name = "word_count_cpp_client",
    srcs = ["cpp_client/client.cc"],
    data = [
        "certs/ca.crt",
        "certs/client.crt",
        "certs/client.key",
    ],
    deps = [
        ":word_count_cc_grpc",
        "//:grpc++",
        "@com_google_absl//absl/flags:flag",
        "@com_google_absl//absl/flags:parse",
        "@com_google_absl//absl/log",
        "@com_google_absl//absl/log:globals",
        "@com_google_absl//absl/log:initialize",
        "@com_google_absl//absl/strings:str_format",
    ],
)
