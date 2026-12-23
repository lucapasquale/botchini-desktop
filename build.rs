fn main() {
    // No link-arg workaround anymore: the Windows cross-build links with
    // real mingw GCC (crt-static), which does not need
    // --allow-multiple-definition. That flag was for the old zig-cc path
    // (compiler_rt duplicate); passing it to lld mangled relocations and
    // the exe crashed at startup with an access violation in .idata.
    let _ = std::env::var("TARGET").unwrap_or_default();
}
