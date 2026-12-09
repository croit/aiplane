// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Generates the ate control-API client and server from `proto/ateapi.proto`
//! with rama's gRPC codegen, which runs a vendored `protoc`. The server stub
//! exists for the tests: an in-process ate-api over TLS.

fn main() {
    println!("cargo::rerun-if-changed=proto/ateapi.proto");
    rama::http::grpc::build::protobuf::configure()
        .compile_protos(&["proto/ateapi.proto"], &["proto"])
        .expect("compile proto/ateapi.proto");
}
