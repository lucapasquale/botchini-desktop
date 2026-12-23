fn main() {
    // zig cc (the cross linker) also pulls compiler_rt.lib, which duplicates
    // Rust's compiler_builtins (___chkstk_ms). Drop the duplicate by telling
    // the linker to keep the first definition.
    println!("cargo::rustc-link-arg=-Wl,--allow-multiple-definition");
}
