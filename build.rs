fn main() {
    // zig cc (the cross linker) also pulls compiler_rt.lib, which duplicates
    // Rust's compiler_builtins (___chkstk_ms). Drop the duplicate by telling
    // the linker to keep the first definition. GNU-ld flag only — the Apple
    // linker rejects it, so scope it to the Windows target.
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows") {
        println!("cargo::rustc-link-arg=-Wl,--allow-multiple-definition");
    }
}
