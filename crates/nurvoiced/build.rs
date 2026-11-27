fn main() {
    // the NurVoice icon in the .exe; does nothing when not building for Windows
    embed_resource::compile("../../packaging/windows/nurvoice.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
