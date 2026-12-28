//! Echo cancellation for the microphone of a gespräch: PipeWire's
//! echo-cancel module (WebRTC), loaded into the daemon's own PipeWire
//! context. Its nodes belong to the daemon and vanish when the module is
//! unloaded or the daemon ends; nothing in the user's PipeWire setup changes.
//!
//! The module runs in monitor mode: instead of a sink every app has to play
//! into, it listens to the output (the reference) and takes what it hears
//! out of the microphone. The capture stream of the gespräch records the
//! module's source instead of the microphone.
//!
//! The module can go on its own: it unloads itself when one of its streams is
//! disconnected, which the session manager does when the output it listens to
//! does not exist or is unplugged. [`EchoCancel`] listens for that, so the
//! module is never destroyed twice, and says so through `on_gone`.

use std::cell::{Cell, UnsafeCell};
use std::ffi::{CString, c_char, c_void};

use pipewire as pw;
use pw::spa::sys::{spa_hook, spa_hook_remove};

unsafe extern "C" {
    // from pipewire/impl-module.h, which the pipewire-sys bindings leave out
    fn pw_context_load_module(
        context: *mut pw::sys::pw_context,
        name: *const c_char,
        args: *const c_char,
        properties: *mut pw::sys::pw_properties,
    ) -> *mut c_void;
    fn pw_impl_module_destroy(module: *mut c_void);
    fn pw_impl_module_add_listener(module: *mut c_void, listener: *mut spa_hook, events: *const ModuleEvents, data: *mut c_void);
}

/// `struct pw_impl_module_events`, version 0.
#[repr(C)]
struct ModuleEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    free: Option<unsafe extern "C" fn(*mut c_void)>,
    initialized: Option<unsafe extern "C" fn(*mut c_void)>,
    registered: Option<unsafe extern "C" fn(*mut c_void)>,
}

static EVENTS: ModuleEvents =
    ModuleEvents { version: 0, destroy: Some(module_destroyed), free: None, initialized: None, registered: None };

/// What the listener on the module needs; its address stays the same while
/// the hook is in the module's list.
struct Watch {
    hook: UnsafeCell<spa_hook>,
    alive: Cell<bool>,
    on_gone: Box<dyn Fn()>,
}

/// The module unloads itself; its pointer is invalid once this returns.
unsafe extern "C" fn module_destroyed(data: *mut c_void) {
    // SAFETY: `data` is the Watch of a living EchoCancel, whose drop takes the
    // hook out of the list first; PipeWire allows removing a hook while it runs
    unsafe {
        let watch = &*data.cast::<Watch>();
        spa_hook_remove(watch.hook.get());
        watch.alive.set(false);
        (watch.on_gone)();
    }
}

/// A loaded echo-cancel module; dropping it removes its nodes.
pub struct EchoCancel {
    module: *mut c_void,
    watch: Box<Watch>,
    /// node.name of the cleaned microphone, the capture target
    pub source: String,
}

impl Drop for EchoCancel {
    fn drop(&mut self) {
        if !self.watch.alive.get() {
            return;
        }
        // SAFETY: the pointer came from pw_context_load_module on this
        // thread's context, which outlives every EchoCancel (both live on
        // the pipewire thread). The module still exists, or the listener had
        // cleared `alive`; without its hook the destroy below calls nobody
        unsafe {
            spa_hook_remove(self.watch.hook.get());
            pw_impl_module_destroy(self.module);
        }
    }
}

/// A string for SPA JSON: quoted, with quotes and backslashes escaped.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The node behind the name of a microphone and whether it is an output whose
/// sound is meant: `<output>.monitor` is what the PulseAudio layer calls an
/// output's monitor, PipeWire knows only the output.
pub fn mic_node(name: &str) -> (&str, bool) {
    name.strip_suffix(".monitor").map_or((name, false), |sink| (sink, true))
}

/// Module arguments: the microphone `mic` (None: the default one) cleaned
/// of what `reference` plays (None: the default output). A missing microphone
/// is waited for (`node.linger`); a missing reference unloads the module,
/// because it passes nothing on without one.
pub fn args(tag: &str, mic: Option<&str>, reference: Option<&str>) -> String {
    let target = |t: Option<&str>| t.map(|t| format!(" target.object = {} node.dont-fallback = true", quoted(t))).unwrap_or_default();
    let mic = mic.map(mic_node);
    let mic_extra = match mic {
        Some((_, true)) => " node.linger = true stream.capture.sink = true",
        Some((_, false)) => " node.linger = true",
        None => "",
    };
    format!(
        "{{ library.name = \"aec/libspa-aec-webrtc\" monitor.mode = true \
         aec.args = {{ webrtc.gain_control = false webrtc.noise_suppression = false webrtc.extended_filter = true }} \
         capture.props = {{ node.name = \"nurvoice-aec-mic-{tag}\" node.description = \"NurVoice echo cancellation (microphone)\"{}{mic_extra} }} \
         source.props = {{ node.name = \"nurvoice-aec-{tag}\" node.description = \"NurVoice echo cancellation\" \
           priority.session = 0 priority.driver = 0 }} \
         sink.props = {{ node.name = \"nurvoice-aec-ref-{tag}\" node.description = \"NurVoice echo cancellation (reference)\"{} }} }}",
        target(mic.map(|m| m.0)),
        target(reference),
    )
}

/// Loads the module; None (logged) where PipeWire lacks it or its WebRTC plugin.
/// `on_gone` runs on this thread when the module unloads itself, from inside
/// PipeWire's cleanup: it may only pass the news on.
pub fn load(
    context: &pw::context::ContextRc,
    tag: &str,
    mic: Option<&str>,
    reference: Option<&str>,
    on_gone: impl Fn() + 'static,
) -> Option<EchoCancel> {
    let name = CString::new("libpipewire-module-echo-cancel").ok()?;
    let args = CString::new(args(tag, mic, reference)).ok()?;
    // SAFETY: valid C strings and this thread's own context; NULL properties
    // are allowed and mean none
    let module = unsafe { pw_context_load_module(context.as_raw_ptr(), name.as_ptr(), args.as_ptr(), std::ptr::null_mut()) };
    if module.is_null() {
        log::warn!("echo cancellation unavailable: PipeWire could not load its echo-cancel module");
        return None;
    }
    // SAFETY: an all-zero spa_hook is the unused state PipeWire expects
    let hook = UnsafeCell::new(unsafe { std::mem::zeroed() });
    let watch = Box::new(Watch { hook, alive: Cell::new(true), on_gone: Box::new(on_gone) });
    // SAFETY: hook and data live in the box, which EchoCancel keeps until the
    // hook is out of the list; EVENTS is static
    unsafe { pw_impl_module_add_listener(module, watch.hook.get(), &EVENTS, (&raw const *watch).cast_mut().cast()) };
    Some(EchoCancel { module, watch, source: format!("nurvoice-aec-{tag}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_arguments_name_the_nodes_and_targets() {
        let a = args("7", Some("alsa_input.\"usb\""), None);
        assert!(a.contains("monitor.mode = true"), "{a}");
        assert!(a.contains("node.name = \"nurvoice-aec-7\""), "{a}");
        assert!(a.contains("target.object = \"alsa_input.\\\"usb\\\"\" node.dont-fallback = true node.linger = true }"), "{a}");
        assert!(a.contains("sink.props = { node.name = \"nurvoice-aec-ref-7\" node.description = \"NurVoice echo cancellation (reference)\" }"), "{a}");
        let b = args("8", None, Some("nv_desk"));
        assert!(b.contains("capture.props = { node.name = \"nurvoice-aec-mic-8\" node.description = \"NurVoice echo cancellation (microphone)\" }"), "{b}");
        assert!(b.contains("target.object = \"nv_desk\" node.dont-fallback = true }"), "a missing output is not waited for: {b}");
        let c = args("9", Some("nv_desk.monitor"), None);
        assert!(c.contains("target.object = \"nv_desk\" node.dont-fallback = true node.linger = true stream.capture.sink = true }"), "{c}");
    }
}
