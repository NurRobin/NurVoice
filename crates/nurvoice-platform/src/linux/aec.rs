//! Echo cancellation for the microphone of a gespräch: PipeWire's
//! echo-cancel module (WebRTC), loaded into the daemon's own PipeWire
//! context. Its nodes belong to the daemon and vanish when the module is
//! unloaded or the daemon ends; nothing in the user's PipeWire setup changes.
//!
//! The module runs in monitor mode: instead of a sink every app has to play
//! into, it listens to the output (the reference) and takes what it hears
//! out of the microphone. The capture stream of the gespräch records the
//! module's source instead of the microphone.

use std::ffi::{CString, c_char, c_void};

use pipewire as pw;

unsafe extern "C" {
    // from pipewire/impl-module.h, which the pipewire-sys bindings leave out
    fn pw_context_load_module(
        context: *mut pw::sys::pw_context,
        name: *const c_char,
        args: *const c_char,
        properties: *mut pw::sys::pw_properties,
    ) -> *mut c_void;
    fn pw_impl_module_destroy(module: *mut c_void);
}

/// A loaded echo-cancel module; dropping it removes its nodes.
pub struct EchoCancel {
    module: *mut c_void,
    /// node.name of the cleaned microphone, the capture target
    pub source: String,
}

impl Drop for EchoCancel {
    fn drop(&mut self) {
        // SAFETY: the pointer came from pw_context_load_module on this
        // thread's context, which outlives every EchoCancel (both live on
        // the pipewire thread), and is destroyed exactly once
        unsafe { pw_impl_module_destroy(self.module) }
    }
}

/// A string for SPA JSON: quoted, with quotes and backslashes escaped.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Module arguments: the microphone `mic` (None: the default one) cleaned
/// of what `reference` plays (None: the default output).
pub fn args(tag: &str, mic: Option<&str>, reference: Option<&str>) -> String {
    let target = |t: Option<&str>| t.map(|t| format!(" target.object = {} node.dont-fallback = true", quoted(t))).unwrap_or_default();
    format!(
        "{{ library.name = \"aec/libspa-aec-webrtc\" monitor.mode = true \
         aec.args = {{ webrtc.gain_control = false webrtc.noise_suppression = false webrtc.extended_filter = true }} \
         capture.props = {{ node.name = \"nurvoice-aec-mic-{tag}\" node.description = \"NurVoice echo cancellation (microphone)\"{} }} \
         source.props = {{ node.name = \"nurvoice-aec-{tag}\" node.description = \"NurVoice echo cancellation\" \
           priority.session = 0 priority.driver = 0 }} \
         sink.props = {{ node.name = \"nurvoice-aec-ref-{tag}\" node.description = \"NurVoice echo cancellation (reference)\"{} }} }}",
        target(mic),
        target(reference),
    )
}

/// Loads the module; None (logged) where PipeWire lacks it or its WebRTC plugin.
pub fn load(context: &pw::context::ContextRc, tag: &str, mic: Option<&str>, reference: Option<&str>) -> Option<EchoCancel> {
    let name = CString::new("libpipewire-module-echo-cancel").ok()?;
    let args = CString::new(args(tag, mic, reference)).ok()?;
    // SAFETY: valid C strings and this thread's own context; NULL properties
    // are allowed and mean none
    let module = unsafe { pw_context_load_module(context.as_raw_ptr(), name.as_ptr(), args.as_ptr(), std::ptr::null_mut()) };
    if module.is_null() {
        log::warn!("echo cancellation unavailable: PipeWire could not load its echo-cancel module");
        return None;
    }
    Some(EchoCancel { module, source: format!("nurvoice-aec-{tag}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_arguments_name_the_nodes_and_targets() {
        let a = args("7", Some("alsa_input.\"usb\""), None);
        assert!(a.contains("monitor.mode = true"), "{a}");
        assert!(a.contains("node.name = \"nurvoice-aec-7\""), "{a}");
        assert!(a.contains("target.object = \"alsa_input.\\\"usb\\\"\" node.dont-fallback = true }"), "{a}");
        assert!(a.contains("sink.props = { node.name = \"nurvoice-aec-ref-7\" node.description = \"NurVoice echo cancellation (reference)\" }"), "{a}");
        let b = args("8", None, Some("nv_desk"));
        assert!(b.contains("capture.props = { node.name = \"nurvoice-aec-mic-8\" node.description = \"NurVoice echo cancellation (microphone)\" }"), "{b}");
        assert!(b.contains("target.object = \"nv_desk\""), "{b}");
    }
}
