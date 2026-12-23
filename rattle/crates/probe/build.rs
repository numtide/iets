fn main() {
    println!("cargo::rerun-if-changed=native/hello.c");
    cc::Build::new().file("native/hello.c").opt_level(2).compile("hello");
}
