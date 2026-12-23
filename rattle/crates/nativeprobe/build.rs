fn main() {
    println!("cargo::rerun-if-changed=native/deep.c");
    cc::Build::new().file("native/deep.c").opt_level(2).compile("deep");
}
