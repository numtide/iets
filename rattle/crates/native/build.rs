/// The C files of `native/`.
fn main() {
    let files =
        ["sha256", "vm", "fault", "files", "program", "copy", "park", "desk", "near"].map(|name| format!("../../native/{name}.c"));
    for file in &files {
        println!("cargo::rerun-if-changed={file}");
    }
    let mut c = cc::Build::new();
    c.include("../embed").files(&files).opt_level(2).flag("-march=x86-64-v3");
    c.warnings(true).extra_warnings(true).compile("native");
}
