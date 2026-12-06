#[cfg(not(target_os = "android"))]
fn main() {
    uniffi::uniffi_bindgen_main();
}

#[cfg(target_os = "android")]
fn main() {}
