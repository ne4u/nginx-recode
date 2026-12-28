//! Compiles the C side against the headers nginx-sys made its bindings from.

use std::env;

fn main() {
    println!("cargo::rerun-if-changed=src/layout.c");
    println!("cargo::rerun-if-env-changed=DEP_NGINX_INCLUDE");

    let includes = env::var_os("DEP_NGINX_INCLUDE").expect("nginx-sys exports DEP_NGINX_INCLUDE");
    cc::Build::new()
        .file("src/layout.c")
        .includes(env::split_paths(&includes))
        // the headers of nginx are not free of warnings
        .warnings(false)
        .compile("recode_c");
}
