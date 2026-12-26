fn main() {
    println!("cargo:rerun-if-changed=src/fuse3_shim.c");
    let lib = pkg_config::Config::new()
        .atleast_version("3.0.0")
        .probe("fuse3")
        .expect("libfuse3 (macFUSE 5.x) not found via pkg-config");

    let mut build = cc::Build::new();
    build.file("src/fuse3_shim.c");
    for inc in &lib.include_paths {
        build.include(inc);
    }
    build.flag_if_supported("-Wno-unused-parameter");
    build.compile("fuse3_shim");
}
