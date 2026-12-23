fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/opentomo/gateway/v1/gateway.proto");
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/opentomo/gateway/v1/gateway.proto"], &["proto"])?;
    Ok(())
}
