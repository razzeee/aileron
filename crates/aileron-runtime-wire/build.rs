fn main() {
    println!("cargo:rerun-if-changed=aileron.Runtime.varlink");
    varlink_generator::cargo_build("aileron.Runtime.varlink");
}
