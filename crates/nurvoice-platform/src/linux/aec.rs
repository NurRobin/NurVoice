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
//!
//! Taking the module down is a race inside PipeWire (seen in 1.0.5, the same
//! in 1.6.12): it forgets a stream before it disconnects it, while the data
//! thread may be about to use it, and the process dies with SIGSEGV. The data
//! thread therefore stands still from before the module's own cleanup until
//! after it, whoever destroys the module.

use std::cell::{Cell, UnsafeCell};
use std::ffi::{CString, c_char, c_int, c_void};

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
    fn pw_context_get_data_loop(context: *mut pw::sys::pw_context) -> *mut c_void;
    fn pw_data_loop_stop(data_loop: *mut c_void) -> c_int;
    fn pw_data_loop_start(data_loop: *mut c_void) -> c_int;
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
    ModuleEvents { version: 0, destroy: Some(module_goes), free: Some(module_gone), initialized: None, registered: None };

/// What the listener on the module needs; its address stays the same while
/// the hook is in the module's list.
struct Watch {
    hook: UnsafeCell<spa_hook>,
    data_loop: *mut c_void,
    /// the module exists and nobody is destroying it
    alive: Cell<bool>,
    /// EchoCancel is destroying it: no news to anybody
    dropping: Cell<bool>,
    on_gone: Box<dyn Fn()>,
}

/// Before the module's own cleanup, see [`first`].
unsafe extern "C" fn module_goes(data: *mut c_void) {
    // SAFETY: `data` is the Watch of a living EchoCancel, whose drop ends the
    // module first; the loop belongs to the context, which outlives both
    unsafe {
        let watch = &*data.cast::<Watch>();
        watch.alive.set(false);
        pw_data_loop_stop(watch.data_loop);
    }
}

/// After it; the module's pointer is invalid once this returns.
unsafe extern "C" fn module_gone(data: *mut c_void) {
    // SAFETY: as above; PipeWire allows removing a hook while it runs
    unsafe {
        let watch = &*data.cast::<Watch>();
        pw_data_loop_start(watch.data_loop);
        spa_hook_remove(watch.hook.get());
        if !watch.dropping.get() {
            (watch.on_gone)();
        }
    }
}

/// Moves a hook that was just added, and so is the last, to the front of its
/// list: its callbacks run before those of the module itself.
///
/// # Safety
/// `hook` is the last one in a list that nobody walks at the moment.
unsafe fn first(hook: *mut spa_hook) {
    // SAFETY: a circular list; behind the last element comes its head
    unsafe {
        let link = &raw mut (*hook).link;
        let (head, prev) = ((*link).next, (*link).prev);
        (*prev).next = head;
        (*head).prev = prev;
        let front = (*head).next;
        (*link).prev = head;
        (*link).next = front;
        (*front).prev = link;
        (*head).next = link;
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
        self.watch.dropping.set(true);
        // SAFETY: the pointer came from pw_context_load_module on this
        // thread's context, which outlives every EchoCancel (both live on
        // the pipewire thread). The module still exists, or module_goes had
        // cleared `alive`; the hook is out of its list when this returns
        unsafe { pw_impl_module_destroy(self.module) }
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
    // SAFETY: this thread's own context
    let data_loop = unsafe { pw_context_get_data_loop(context.as_raw_ptr()) };
    let watch = Box::new(Watch { hook, data_loop, alive: Cell::new(true), dropping: Cell::new(false), on_gone: Box::new(on_gone) });
    // SAFETY: hook and data live in the box, which EchoCancel keeps until the
    // hook is out of the list; EVENTS is static
    unsafe {
        pw_impl_module_add_listener(module, watch.hook.get(), &EVENTS, (&raw const *watch).cast_mut().cast());
        first(watch.hook.get());
    }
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
