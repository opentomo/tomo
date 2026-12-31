fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/opentomo/gateway/v1/gateway.proto");
    println!("cargo:rerun-if-changed=proto/grpc/health/v1/health.proto");
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(
            &[
                "proto/opentomo/gateway/v1/gateway.proto",
                "proto/grpc/health/v1/health.proto",
            ],
            &["proto"],
        )?;
    Ok(())
}
