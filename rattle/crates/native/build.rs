/// The C files of `native/`, compiled as `tools/build.sh` does it.
fn main() {
    let files =
        ["sha256", "vm", "fault", "files", "program", "copy", "park", "desk", "near"].map(|name| format!("../../native/{name}.c"));
    for file in &files {
        println!("cargo::rerun-if-changed={file}");
    }
    let mut c = cc::Build::new();
    c.include("../embed").files(&files).opt_level(2);
    if std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|arch| arch == "x86_64") {
        c.flag("-march=x86-64-v3");
    }
    c.warnings(true).extra_warnings(true).compile("native");
}
