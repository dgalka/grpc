fn main() -> Result<(), Box<dyn std::error::Error>> {
    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    // SAFETY: build scripts run single-threaded before invoking prost-build.
    unsafe {
        std::env::set_var("PROTOC", protoc);
    }
    println!("cargo:rerun-if-changed=../proto/word_count.proto");
    tonic_prost_build::compile_protos("../proto/word_count.proto")?;
    Ok(())
}
