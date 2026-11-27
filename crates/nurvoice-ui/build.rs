fn main() {
    // own look throughout; the style only matters for the few std widgets (ScrollView).
    // Texts are English in the .slint files (@tr); the translations in
    // lang/<code>/LC_MESSAGES/nurvoice-ui.po are compiled in, without a context
    // per component, so one msgid means the same everywhere.
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_bundled_translations("lang")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
    // the compiler names the .slint files it read, not the catalogs
    println!("cargo:rerun-if-changed=lang");
    // the NurVoice icon in the .exe; does nothing when not building for Windows
    embed_resource::compile("../../packaging/windows/nurvoice.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
