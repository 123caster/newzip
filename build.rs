fn main() {
    println!("cargo:rerun-if-changed=newzip.rc");
    println!("cargo:rerun-if-changed=assets/NewZip.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some()
        && std::env::var_os("CARGO_FEATURE_GUI").is_some()
    {
        embed_resource::compile_for("newzip.rc", ["newzip-gui"], embed_resource::NONE)
            .manifest_required()
            .expect("failed to embed the NewZip icon");
    }
}
