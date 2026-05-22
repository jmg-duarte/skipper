fn main() {
    // `include_str!("schema.sql")` in lib.rs isn't tracked by cargo's
    // incremental rebuild — without this hint, edits to schema.sql land in
    // the source tree but never make it into the compiled binary.
    println!("cargo:rerun-if-changed=src/schema.sql");
}
