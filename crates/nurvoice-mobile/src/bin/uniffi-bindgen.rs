//! The UniFFI bindings generator, pinned to the uniffi version of this
//! crate. Host-only; see scripts/build-ios-core.sh.
fn main() {
    uniffi::uniffi_bindgen_main()
}
