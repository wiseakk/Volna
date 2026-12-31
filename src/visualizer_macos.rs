//! macOS front-end: CoreAudio process tap over a private aggregate device.
//!
//! Every symbol is resolved through `dlopen`/`dlsym` instead of a link-time
//! dependency: the tap entry points (`AudioHardwareCreateProcessTap` and
//! friends) only exist on macOS 14.2+, and a hard link would abort the whole
//! binary through dyld on older Intel Macs. A missing symbol or the missing
//! `CATapDescription` class simply makes capture unavailable (`None`); the
//! player itself never depends on any of this.
//!
//! The setup runs synchronously on the caller thread (CoreAudio object and
//! Objective-C calls do not require the main thread) so `None` can mean
//! "capture unavailable" and the app can toast once. The tap delivers audio
//! through an `AudioDeviceIOProc` on CoreAudio's realtime thread; the callback
//! decodes frames to mono and pushes them into a fixed SPSC ring (no
//! allocation, no locking). A worker thread drains the ring into the shared
//! analysis pipeline and feeds zeros while the ring stays empty, so silence,
//! pauses and a stalled tap decay the spectrum instead of freezing it (the
//! zero-buffer regression on macOS 26.x makes this mandatory).
//!
//! Decoding and the analysis pipeline are shared with [`crate::visualizer`]:
//! the tap format is read as an `AudioStreamBasicDescription` and parsed with
//! the host-independent parser, so the decode path is byte-for-byte
//! compatible with the other front-ends.

use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{mem, ptr, slice, thread, thread::JoinHandle};

use crate::visualizer::{
    CaptureFormat, SpectrumPipeline, VisualizerHandle, decode_frame_mono, log_timing_line,
    open_timing_log, parse_asbd, wall_secs,
};

type AudioObjectID = u32;
type OSStatus = i32;
type Class = *mut c_void;
type Sel = *const c_void;

// Property selectors and dictionary keys (AudioHardware.h), duplicated as
// raw values so the module stays free of any CoreAudio crate dependency.
const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const TRANSLATE_PID_TO_PROCESS_OBJECT: u32 = u32::from_be_bytes(*b"id2p");
const K_AUDIO_TAP_PROPERTY_UID: u32 = 0x7475_6964;
const K_AUDIO_TAP_PROPERTY_FORMAT: u32 = 0x7466_6d74;
const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = 0x676c_6f62;
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const RTLD_NOW: i32 = 0x2;
const RTLD_LOCAL: i32 = 0x4;

/// Capacity of the mono ring in samples (a power of two): ~1.4 s at 48 kHz,
/// far more than any scheduling hiccup the worker can ride out.
const RING_CAP: usize = 1 << 16;
const RING_MASK: usize = RING_CAP - 1;

/// How often the worker looks for new tap audio. When nothing arrived within
/// one window it feeds zeros for that window, mirroring the WASAPI wait
/// timeout.
const POLL: Duration = Duration::from_millis(10);

/// Frames decoded per ring push inside the IOProc (2 KB of stack).
const SCRATCH: usize = 512;

/// Instance counter for the aggregate device UID, so two Volna processes
/// (or a re-enabled visualiser) never collide on the same UID.
static AGGREGATE_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[repr(C)]
struct AudioObjectPropertyAddress {
    m_selector: u32,
    m_scope: u32,
    m_element: u32,
}

/// Mirror of the CoreAudio `AudioBuffer`/`AudioBufferList` structs. The
/// explicit pad reproduces the C layout: `AudioBuffer` holds a pointer, so
/// `mBuffers` starts 8 bytes into `AudioBufferList`.
#[repr(C)]
struct AudioBuffer {
    m_number_channels: u32,
    m_data_byte_size: u32,
    m_data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    m_number_buffers: u32,
    _pad: u32,
    m_buffers: [AudioBuffer; 1],
}

/// The `AudioDeviceIOProc` callback signature (7 arguments, C ABI). The
/// timestamp parameters are never touched, so they stay opaque pointers.
type IOProcFn = unsafe extern "C" fn(
    AudioObjectID,
    *const c_void,
    *const AudioBufferList,
    *const c_void,
    *mut c_void,
    *const c_void,
    *mut c_void,
) -> OSStatus;

/// Everything the IOProc callback touches. Heap-allocated once and handed to
/// CoreAudio as the client data; it stays valid until the device is stopped
/// and the IOProc destroyed.
struct CaptureContext {
    fmt: CaptureFormat,
    ring: MonoRing,
}

/// Fixed-capacity single-producer single-consumer ring of mono samples. The
/// IOProc thread pushes (dropping the newest samples when full), the worker
/// drains. Indices are monotonic counters; slot access is masked. The buffer
/// sits behind an `UnsafeCell`: producer and consumer run on different
/// threads, and writing through `&self` would be an aliasing violation — the
/// SPSC discipline (one writer, one reader, disjoint slots, release/acquire
/// index ordering) is the safety contract.
struct MonoRing {
    buf: UnsafeCell<Vec<f32>>,
    write: AtomicUsize,
    read: AtomicUsize,
}

impl MonoRing {
    fn new() -> Self {
        Self {
            buf: UnsafeCell::new(vec![0.0; RING_CAP]),
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
        }
    }

    /// Producer side: appends as many samples as fit and drops the rest when
    /// the ring is full. Allocation-free and lock-free; a full ring means the
    /// consumer stalled for longer than the ring holds (~1.4 s at 48 kHz),
    /// i.e. severe thread starvation. Keeping the earlier samples preserves
    /// the pipeline's continuous timeline; the display catches up within a
    /// second either way.
    fn push(&self, samples: &[f32]) {
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let space = RING_CAP.saturating_sub(write.wrapping_sub(read));
        let n = samples.len().min(space);
        // SAFETY: single producer; the consumer only reads slots committed
        // before the write index, so element accesses cannot overlap.
        let buf = unsafe { &mut *self.buf.get() };
        for (i, sample) in samples.iter().take(n).enumerate() {
            buf[(write.wrapping_add(i)) & RING_MASK] = *sample;
        }
        self.write.store(write.wrapping_add(n), Ordering::Release);
    }

    /// Consumer side: drains up to `max` samples committed before the write
    /// index was loaded.
    fn drain(&self, out: &mut Vec<f32>, max: usize) {
        let write = self.write.load(Ordering::Acquire);
        let mut read = self.read.load(Ordering::Relaxed);
        // SAFETY: single consumer; the producer only writes slots after the
        // read index, so element accesses cannot overlap.
        let buf = unsafe { &*self.buf.get() };
        while read < write && out.len() < max {
            out.push(buf[read & RING_MASK]);
            read = read.wrapping_add(1);
        }
        self.read.store(read, Ordering::Release);
    }
}

/// Typed `objc_msgSend` shapes used by the tap setup. Integer arguments are
/// register-passed, so the BOOL/NSInteger widths only matter for the value.
type MsgSend0 = unsafe extern "C" fn(Class, Sel) -> *mut c_void;
type MsgSend1 = unsafe extern "C" fn(*mut c_void, Sel, *mut c_void);
type MsgSendInit = unsafe extern "C" fn(*mut c_void, Sel, *mut c_void) -> *mut c_void;
type MsgNumber = unsafe extern "C" fn(Class, Sel, u32) -> *mut c_void;
type MsgSendMute = unsafe extern "C" fn(*mut c_void, Sel, i64);
type MsgSendBool = unsafe extern "C" fn(*mut c_void, Sel, i8);
type MsgSendVoid = unsafe extern "C" fn(*mut c_void, Sel);

/// Function pointers resolved through `dlsym`, grouped so the worker owns
/// everything it needs for teardown without any link-time dependency. Every
/// member is a function pointer, so the struct is `Send`/`Sync` as is.
struct CoreAudioApi {
    // libobjc
    look_up_class: unsafe extern "C" fn(*const c_char) -> Class,
    sel_register_name: unsafe extern "C" fn(*const c_char) -> Sel,
    msg_alloc: MsgSend0,
    msg_init: MsgSendInit,
    msg_set_mute: MsgSendMute,
    msg_set_name: MsgSend1,
    msg_set_bool: MsgSendBool,
    msg_release: MsgSendVoid,
    msg_number: MsgNumber,
    // CoreFoundation
    cf_string_create: unsafe extern "C" fn(*mut c_void, *const c_char, u32) -> *mut c_void,
    cf_dict_create: unsafe extern "C" fn(
        *mut c_void,
        *const *const c_void,
        *const *const c_void,
        i64,
        *const c_void,
        *const c_void,
    ) -> *mut c_void,
    cf_array_create:
        unsafe extern "C" fn(*mut c_void, *const *const c_void, i64, *const c_void) -> *mut c_void,
    cf_release: unsafe extern "C" fn(*mut c_void),
    // Shared boolean constants for dictionary values (data symbols, not
    // functions): no allocation, no ownership bookkeeping.
    bool_true: *mut c_void,
    bool_false: *mut c_void,
    // Constant callback tables for CF container creation (data symbols, not
    // functions): the addresses handed to CFDictionaryCreate/CFArrayCreate.
    dict_key_callbacks: *const c_void,
    dict_value_callbacks: *const c_void,
    array_callbacks: *const c_void,
    // CoreAudio
    get_property_data: unsafe extern "C" fn(
        AudioObjectID,
        *const AudioObjectPropertyAddress,
        u32,
        *const c_void,
        *mut u32,
        *mut c_void,
    ) -> OSStatus,
    create_process_tap: unsafe extern "C" fn(*const c_void, *mut AudioObjectID) -> OSStatus,
    destroy_process_tap: unsafe extern "C" fn(AudioObjectID) -> OSStatus,
    create_aggregate_device: unsafe extern "C" fn(*const c_void, *mut AudioObjectID) -> OSStatus,
    destroy_aggregate_device: unsafe extern "C" fn(AudioObjectID) -> OSStatus,
    create_io_proc_id: unsafe extern "C" fn(
        AudioObjectID,
        IOProcFn,
        *mut c_void,
        *mut Option<IOProcFn>,
    ) -> OSStatus,
    destroy_io_proc_id: unsafe extern "C" fn(AudioObjectID, Option<IOProcFn>) -> OSStatus,
    device_start: unsafe extern "C" fn(AudioObjectID, Option<IOProcFn>) -> OSStatus,
    device_stop: unsafe extern "C" fn(AudioObjectID, Option<IOProcFn>) -> OSStatus,
}

/// Resolves every symbol through `dlopen`/`dlsym`. Returns `None` when a
/// library or symbol is missing, which degrades the visualiser to idle
/// instead of crashing on old systems. The library handles are intentionally
/// never closed: these are process-lifetime system libraries and the worker
/// keeps calling through the pointers for the whole capture.
fn load_api() -> Option<CoreAudioApi> {
    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    let sym = |handle: *mut c_void, name: &[u8]| -> *mut c_void {
        unsafe { dlsym(handle, name.as_ptr() as *const c_char) }
    };
    let open = |path: &[u8]| -> *mut c_void {
        unsafe { dlopen(path.as_ptr() as *const c_char, RTLD_NOW | RTLD_LOCAL) }
    };
    let fn_sym = |handle: *mut c_void, name: &[u8]| -> Option<*mut c_void> {
        let p = sym(handle, name);
        (!p.is_null()).then_some(p)
    };
    let data_sym = |handle: *mut c_void, name: &[u8]| -> Option<*mut c_void> {
        let p = sym(handle, name);
        (!p.is_null()).then_some(p)
    };

    let coreaudio = open(b"/System/Library/Frameworks/CoreAudio.framework/CoreAudio\0");
    let corefoundation =
        open(b"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation\0");
    let libobjc = open(b"/usr/lib/libobjc.A.dylib\0");
    if coreaudio.is_null() || corefoundation.is_null() || libobjc.is_null() {
        return None;
    }

    // `objc_msgSend` is variadic in C; calling it through a precisely typed
    // function pointer (the shapes below) is the standard ABI-compatible
    // technique and matches how every Rustobjc-style bridge does it.
    macro_rules! fnp {
        ($handle:expr, $name:expr, $ty:ty) => {
            // Raw symbol addresses are pointer-sized; fn pointers have the
            // same layout, so a transmute is the only way to get a typed
            // pointer out of `dlsym` (fn pointer types have no `from_raw`).
            unsafe { mem::transmute::<*mut c_void, $ty>(fn_sym($handle, $name)?) }
        };
    }

    // CFBooleanRef globals are pointer slots, unlike the callback
    // structs below, which are exported by value. Passing a slot as a
    // CF object crashes the dictionary's retain callback.
    let boolean = |name: &[u8]| {
        let slot = data_sym(corefoundation, name)?;
        // SAFETY: only called for kCFBooleanTrue and kCFBooleanFalse,
        // both exported as const CFBooleanRef by CoreFoundation.
        let value = unsafe { slot.cast::<*mut c_void>().read() };
        (!value.is_null()).then_some(value)
    };

    Some(CoreAudioApi {
        look_up_class: fnp!(
            libobjc,
            b"objc_lookUpClass\0",
            unsafe extern "C" fn(*const c_char) -> Class
        ),
        sel_register_name: fnp!(
            libobjc,
            b"sel_registerName\0",
            unsafe extern "C" fn(*const c_char) -> Sel
        ),
        msg_alloc: fnp!(libobjc, b"objc_msgSend\0", MsgSend0),
        msg_init: fnp!(libobjc, b"objc_msgSend\0", MsgSendInit),
        msg_set_mute: fnp!(libobjc, b"objc_msgSend\0", MsgSendMute),
        msg_set_name: fnp!(libobjc, b"objc_msgSend\0", MsgSend1),
        msg_set_bool: fnp!(libobjc, b"objc_msgSend\0", MsgSendBool),
        msg_release: fnp!(libobjc, b"objc_msgSend\0", MsgSendVoid),
        msg_number: fnp!(libobjc, b"objc_msgSend\0", MsgNumber),
        cf_string_create: fnp!(
            corefoundation,
            b"CFStringCreateWithCString\0",
            unsafe extern "C" fn(*mut c_void, *const c_char, u32) -> *mut c_void
        ),
        cf_dict_create: fnp!(
            corefoundation,
            b"CFDictionaryCreate\0",
            unsafe extern "C" fn(
                *mut c_void,
                *const *const c_void,
                *const *const c_void,
                i64,
                *const c_void,
                *const c_void,
            ) -> *mut c_void
        ),
        cf_array_create: fnp!(
            corefoundation,
            b"CFArrayCreate\0",
            unsafe extern "C" fn(
                *mut c_void,
                *const *const c_void,
                i64,
                *const c_void,
            ) -> *mut c_void
        ),
        cf_release: fnp!(
            corefoundation,
            b"CFRelease\0",
            unsafe extern "C" fn(*mut c_void)
        ),
        bool_true: boolean(b"kCFBooleanTrue\0")?,
        bool_false: boolean(b"kCFBooleanFalse\0")?,
        dict_key_callbacks: data_sym(corefoundation, b"kCFTypeDictionaryKeyCallBacks\0")?
            as *const c_void,
        dict_value_callbacks: data_sym(corefoundation, b"kCFTypeDictionaryValueCallBacks\0")?
            as *const c_void,
        array_callbacks: data_sym(corefoundation, b"kCFTypeArrayCallBacks\0")? as *const c_void,
        get_property_data: fnp!(
            coreaudio,
            b"AudioObjectGetPropertyData\0",
            unsafe extern "C" fn(
                AudioObjectID,
                *const AudioObjectPropertyAddress,
                u32,
                *const c_void,
                *mut u32,
                *mut c_void,
            ) -> OSStatus
        ),
        create_process_tap: fnp!(
            coreaudio,
            b"AudioHardwareCreateProcessTap\0",
            unsafe extern "C" fn(*const c_void, *mut AudioObjectID) -> OSStatus
        ),
        destroy_process_tap: fnp!(
            coreaudio,
            b"AudioHardwareDestroyProcessTap\0",
            unsafe extern "C" fn(AudioObjectID) -> OSStatus
        ),
        create_aggregate_device: fnp!(
            coreaudio,
            b"AudioHardwareCreateAggregateDevice\0",
            unsafe extern "C" fn(*const c_void, *mut AudioObjectID) -> OSStatus
        ),
        destroy_aggregate_device: fnp!(
            coreaudio,
            b"AudioHardwareDestroyAggregateDevice\0",
            unsafe extern "C" fn(AudioObjectID) -> OSStatus
        ),
        create_io_proc_id: fnp!(
            coreaudio,
            b"AudioDeviceCreateIOProcID\0",
            unsafe extern "C" fn(
                AudioObjectID,
                IOProcFn,
                *mut c_void,
                *mut Option<IOProcFn>,
            ) -> OSStatus
        ),
        destroy_io_proc_id: fnp!(
            coreaudio,
            b"AudioDeviceDestroyIOProcID\0",
            unsafe extern "C" fn(AudioObjectID, Option<IOProcFn>) -> OSStatus
        ),
        device_start: fnp!(
            coreaudio,
            b"AudioDeviceStart\0",
            unsafe extern "C" fn(AudioObjectID, Option<IOProcFn>) -> OSStatus
        ),
        device_stop: fnp!(
            coreaudio,
            b"AudioDeviceStop\0",
            unsafe extern "C" fn(AudioObjectID, Option<IOProcFn>) -> OSStatus
        ),
    })
}

/// NUL-terminated byte literals as `*const c_char` for the objc API. The
/// literals are `'static`, so the pointer stays valid for the call.
fn cstr(s: &[u8]) -> *const c_char {
    s.as_ptr() as *const c_char
}

/// Creates a `CFStringRef` from a NUL-free Rust string. The string is copied
/// by CoreFoundation, so the caller's buffer only needs to outlive the call.
/// Returns a +1 reference the caller owns (and must `CFRelease`).
///
/// # Safety
/// `api` must point to a fully initialised [`CoreAudioApi`].
unsafe fn cf_string(api: &CoreAudioApi, s: &str) -> *mut c_void {
    let mut buf = vec![0u8; s.len() + 1];
    buf[..s.len()].copy_from_slice(s.as_bytes());
    // buf[s.len()] stays 0: the NUL terminator CFStringCreateWithCString needs.
    // SAFETY: the buffer outlives the call and is NUL-terminated, as the
    // function contract requires.
    unsafe {
        (api.cf_string_create)(
            ptr::null_mut(),
            buf.as_ptr() as *const c_char,
            K_CF_STRING_ENCODING_UTF8,
        )
    }
}

/// The `AudioDeviceIOProc` callback, running on CoreAudio's realtime thread.
/// Decodes the tapped audio (third argument, `inInputData`) to mono frames —
/// allocation-free — and pushes them into the SPSC ring. Anything unexpected
/// (null pointers, a buffer whose channel count disagrees with the tap format)
/// is skipped silently: the worker feeds zeros and the spectrum decays, so a
/// malformed buffer can never crash the audio thread or the player.
///
/// # Safety
/// `in_client_data` must be a valid [`CaptureContext`] pointer for the whole
/// lifetime of the IOProc, per the SPSC discipline documented on [`MonoRing`].
unsafe extern "C" fn io_proc(
    _in_device: AudioObjectID,
    _in_now: *const c_void,
    in_input_data: *const AudioBufferList,
    _in_input_time: *const c_void,
    _out_output_data: *mut c_void,
    _in_output_time: *const c_void,
    in_client_data: *mut c_void,
) -> OSStatus {
    if in_input_data.is_null() || in_client_data.is_null() {
        return 0;
    }
    // SAFETY: per the function contract, `in_client_data` points to a live
    // CaptureContext and `in_input_data` to a buffer list CoreAudio just
    // filled; both outlive this callback invocation.
    unsafe {
        let ctx = &*(in_client_data as *const CaptureContext);
        let fmt = ctx.fmt;
        let abl = &*in_input_data;
        let n_buffers = abl.m_number_buffers as usize;
        if n_buffers == 0 {
            return 0;
        }
        // The C struct is a flexible array: read exactly `mNumberBuffers`
        // entries starting at `m_buffers`. The allocation CoreAudio made is
        // that large.
        let buffers: &[AudioBuffer] =
            slice::from_raw_parts((&raw const abl.m_buffers).cast::<AudioBuffer>(), n_buffers);
        let mut scratch = [0.0f32; SCRATCH];
        for buf in buffers {
            // A buffer whose channel count disagrees with the tap format
            // cannot hold complete interleaved frames; skip it rather than
            // misdecode.
            if buf.m_number_channels as usize != fmt.channels {
                continue;
            }
            if buf.m_data.is_null() || buf.m_data_byte_size == 0 {
                continue;
            }
            let data = buf.m_data as *const u8;
            let n_bytes = buf.m_data_byte_size as usize;
            let mut offset = 0;
            while offset + fmt.frame_bytes <= n_bytes {
                let mut filled = 0;
                while offset + fmt.frame_bytes <= n_bytes && filled < SCRATCH {
                    scratch[filled] = decode_frame_mono(
                        &fmt,
                        slice::from_raw_parts(data.add(offset), fmt.frame_bytes),
                    );
                    filled += 1;
                    offset += fmt.frame_bytes;
                }
                ctx.ring.push(&scratch[..filled]);
            }
        }
    }
    0
}

/// Everything the worker needs for the capture lifetime plus teardown. The
/// raw pointers and function pointers make it non-`Send` by default; the
/// manual impl below is the soundness contract.
struct CaptureSetup {
    api: CoreAudioApi,
    tap_id: AudioObjectID,
    aggregate_id: AudioObjectID,
    io_proc_id: Option<IOProcFn>,
    /// Heap [`CaptureContext`]: the IOProc pushes into its ring, the worker
    /// drains it, and the worker frees it after the IOProc is destroyed.
    ctx: *mut CaptureContext,
    fmt: CaptureFormat,
}

// SAFETY: every member is thread-agnostic. `CoreAudioApi` holds function
// pointers (code, no thread affinity) and pointers to immutable constant
// callback tables. The CoreAudio object ids and the IOProc handle are plain
// values. `ctx` is a heap pointer the worker owns outright: the IOProc thread
// only reaches it through its own client-data pointer under the SPSC ring
// discipline, and teardown stops and destroys the IOProc before the worker
// frees `ctx`, so no access can outlive the allocation.
unsafe impl Send for CaptureSetup {}

/// Synchronous CoreAudio setup on the caller thread: default output device →
/// UID → process tap → private aggregate device → IOProc → start. Every
/// failure path unwinds the resources created so far and returns `None`, so
/// the visualiser stays idle and playback is unaffected.
fn setup(pid: u32) -> Option<CaptureSetup> {
    let pid = i32::try_from(pid).ok().filter(|p| *p > 0)?;
    let api = load_api()?;
    // Resources tracked so any failure can unwind cleanly; on success they are
    // copied into the returned [`CaptureSetup`] (all fields are `Copy`).
    let mut tap_desc: *mut c_void = ptr::null_mut();
    let mut tap_id: AudioObjectID = 0;
    let mut tap_uid_cf: *mut c_void = ptr::null_mut();
    let mut sub_dict: *mut c_void = ptr::null_mut();
    let mut taps_array: *mut c_void = ptr::null_mut();
    let mut agg_name_cf: *mut c_void = ptr::null_mut();
    let mut agg_uid_cf: *mut c_void = ptr::null_mut();
    let mut agg_dict: *mut c_void = ptr::null_mut();
    let mut aggregate_id: AudioObjectID = 0;
    let mut io_proc_id: Option<IOProcFn> = None;

    // Uniform unwind for every failure below: cleanup skips whatever was
    // never created (all trackers start null/zero), so no path can leak.
    macro_rules! bail {
        () => {
            // SAFETY: every tracker is a live resource or null, exactly the
            // contract cleanup documents.
            unsafe {
                cleanup(
                    &api,
                    &mut tap_desc,
                    &mut tap_id,
                    &mut tap_uid_cf,
                    &mut sub_dict,
                    &mut taps_array,
                    &mut agg_name_cf,
                    &mut agg_uid_cf,
                    &mut agg_dict,
                    &mut aggregate_id,
                    &mut io_proc_id,
                );
            }
            return None;
        };
    }

    // A CoreAudio process object is not a Unix PID. Never create an empty
    // tap or use the system output if this exact child cannot be resolved.
    let mut process_id: AudioObjectID = 0;
    let addr = AudioObjectPropertyAddress {
        m_selector: TRANSLATE_PID_TO_PROCESS_OBJECT,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size = mem::size_of_val(&process_id) as u32;
    let status = unsafe {
        (api.get_property_data)(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            mem::size_of_val(&pid) as u32,
            (&raw const pid).cast(),
            &mut size,
            (&raw mut process_id).cast(),
        )
    };
    if status != 0 || process_id == 0 || size != 4 {
        bail!();
    }
    let cat_class = unsafe { (api.look_up_class)(cstr(b"CATapDescription\0")) };
    let number_cls = unsafe { (api.look_up_class)(cstr(b"NSNumber\0")) };
    let array_cls = unsafe { (api.look_up_class)(cstr(b"NSArray\0")) };
    if cat_class.is_null() || number_cls.is_null() || array_cls.is_null() {
        bail!();
    }
    let sel = |s: &[u8]| unsafe { (api.sel_register_name)(cstr(s)) };
    let number =
        unsafe { (api.msg_number)(number_cls, sel(b"numberWithUnsignedInt:\0"), process_id) };
    if number.is_null() {
        bail!();
    }
    let processes = unsafe { (api.msg_init)(array_cls, sel(b"arrayWithObject:\0"), number) };
    if processes.is_null() {
        bail!();
    }
    let tap_desc_raw = unsafe {
        (api.msg_init)(
            (api.msg_alloc)(cat_class, sel(b"alloc\0")),
            sel(b"initStereoMixdownOfProcesses:\0"),
            processes,
        )
    };
    if tap_desc_raw.is_null() {
        bail!();
    }
    tap_desc = tap_desc_raw;

    // 4. Configure the tap: unmuted (captured audio still reaches the
    //    speakers), named, private and inclusive (only the specified mpv).
    let sel_set_mute = unsafe { (api.sel_register_name)(cstr(b"setMuteBehavior:\0")) };
    unsafe { (api.msg_set_mute)(tap_desc, sel_set_mute, 0) }; // CATapUnmuted = 0
    let sel_set_name = unsafe { (api.sel_register_name)(cstr(b"setName:\0")) };
    let tap_name = unsafe { cf_string(&api, "Volna visualizer tap") };
    if tap_name.is_null() {
        bail!();
    }
    unsafe {
        (api.msg_set_name)(tap_desc, sel_set_name, tap_name);
        (api.cf_release)(tap_name); // setName copies the string
    }
    let sel_set_private = unsafe { (api.sel_register_name)(cstr(b"setPrivate:\0")) };
    unsafe { (api.msg_set_bool)(tap_desc, sel_set_private, 1) };
    let sel_set_exclusive = unsafe { (api.sel_register_name)(cstr(b"setExclusive:\0")) };
    unsafe { (api.msg_set_bool)(tap_desc, sel_set_exclusive, 0) };

    // 5. Create the tap object; the description is spent once the tap exists.
    let status = unsafe { (api.create_process_tap)(tap_desc as *const c_void, &mut tap_id) };
    let sel_release = unsafe { (api.sel_register_name)(cstr(b"release\0")) };
    unsafe {
        (api.msg_release)(tap_desc, sel_release);
        tap_desc = ptr::null_mut();
    }
    if status != 0 || tap_id == 0 {
        bail!();
    }

    // 6. Tap UID as a CFString (create rule, +1), for the aggregate sub-tap
    //    dictionary.
    let mut size = mem::size_of::<*mut c_void>() as u32;
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_TAP_PROPERTY_UID,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let status = unsafe {
        (api.get_property_data)(
            tap_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            &mut tap_uid_cf as *mut *mut c_void as *mut c_void,
        )
    };
    if status != 0 || tap_uid_cf.is_null() {
        bail!();
    }

    // 7. Tap format as an AudioStreamBasicDescription (40 bytes), parsed by
    //    the host-independent parser shared with the other front-ends.
    let mut asbd = [0u8; 40];
    let mut size = 40u32;
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_TAP_PROPERTY_FORMAT,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let status = unsafe {
        (api.get_property_data)(
            tap_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            asbd.as_mut_ptr() as *mut c_void,
        )
    };
    let fmt = if status != 0 { None } else { parse_asbd(&asbd) };
    let Some(fmt) = fmt else {
        bail!();
    };

    // 8. Sub-tap dictionary: { "uid": <tap uid>, "drift": true }.
    let key_uid = unsafe { cf_string(&api, "uid") };
    let key_drift = unsafe { cf_string(&api, "drift") };
    let keys = [key_uid, key_drift];
    let values = [tap_uid_cf, api.bool_true];
    // A NULL key or value would crash the dictionary's retain callbacks.
    if keys.iter().chain(values.iter()).any(|p| p.is_null()) {
        unsafe {
            for k in keys {
                if !k.is_null() {
                    (api.cf_release)(k);
                }
            }
        }
        bail!();
    }
    let sub = unsafe {
        (api.cf_dict_create)(
            ptr::null_mut(),
            keys.as_ptr() as *const *const c_void,
            values.as_ptr() as *const *const c_void,
            2,
            api.dict_key_callbacks,
            api.dict_value_callbacks,
        )
    };
    if sub.is_null() {
        // The dictionary was not created, so it took no ownership: drop the
        // key references ourselves, then unwind the tracked resources.
        unsafe {
            (api.cf_release)(key_uid);
            (api.cf_release)(key_drift);
        }
        bail!();
    }
    sub_dict = sub;
    // The dictionary retains its keys and values; drop our own references.
    unsafe {
        (api.cf_release)(key_uid);
        (api.cf_release)(key_drift);
        (api.cf_release)(tap_uid_cf);
        tap_uid_cf = ptr::null_mut();
    }

    // 9. Taps array holding the single sub-tap dictionary.
    let taps = [sub_dict];
    let arr = unsafe {
        (api.cf_array_create)(
            ptr::null_mut(),
            taps.as_ptr() as *const *const c_void,
            1,
            api.array_callbacks,
        )
    };
    if arr.is_null() {
        bail!();
    }
    taps_array = arr;
    unsafe { (api.cf_release)(sub_dict) };
    sub_dict = ptr::null_mut();

    // 10. Aggregate device dictionary: name, uid, taps, tapautostart (false —
    //     the IOProc is started manually below), private (true).
    let instance = AGGREGATE_INSTANCE.fetch_add(1, Ordering::Relaxed);
    agg_name_cf = unsafe { cf_string(&api, "Volna visualizer aggregate") };
    agg_uid_cf = unsafe {
        cf_string(
            &api,
            &format!(
                "com.volna.visualizer.aggregate.{}.{}",
                std::process::id(),
                instance
            ),
        )
    };
    let key_name = unsafe { cf_string(&api, "name") };
    let key_agg_uid = unsafe { cf_string(&api, "uid") };
    let key_taps = unsafe { cf_string(&api, "taps") };
    let key_autostart = unsafe { cf_string(&api, "tapautostart") };
    let key_private = unsafe { cf_string(&api, "private") };
    let a_keys = [key_name, key_agg_uid, key_taps, key_autostart, key_private];
    let a_values = [
        agg_name_cf,
        agg_uid_cf,
        taps_array,
        api.bool_false,
        api.bool_true,
    ];
    // Under memory pressure CFStringCreate can return NULL; the dictionary's
    // retain callbacks would crash on a NULL key or value, so unwind early.
    if a_keys.iter().chain(a_values.iter()).any(|p| p.is_null()) {
        unsafe {
            for k in a_keys {
                if !k.is_null() {
                    (api.cf_release)(k);
                }
            }
        }
        bail!();
    }
    let dict = unsafe {
        (api.cf_dict_create)(
            ptr::null_mut(),
            a_keys.as_ptr() as *const *const c_void,
            a_values.as_ptr() as *const *const c_void,
            5,
            api.dict_key_callbacks,
            api.dict_value_callbacks,
        )
    };
    // Release the strings/arrays we created; the dictionary holds its own
    // references through the value callbacks.
    unsafe {
        for k in a_keys {
            (api.cf_release)(k);
        }
        (api.cf_release)(agg_name_cf);
        agg_name_cf = ptr::null_mut();
        (api.cf_release)(agg_uid_cf);
        agg_uid_cf = ptr::null_mut();
        (api.cf_release)(taps_array);
        taps_array = ptr::null_mut();
    }
    if dict.is_null() {
        bail!();
    }
    agg_dict = dict;

    // 11. Create the private aggregate device around the tap.
    let status =
        unsafe { (api.create_aggregate_device)(agg_dict as *const c_void, &mut aggregate_id) };
    unsafe { (api.cf_release)(agg_dict) };
    agg_dict = ptr::null_mut();
    if status != 0 || aggregate_id == 0 {
        unsafe {
            cleanup(
                &api,
                &mut tap_desc,
                &mut tap_id,
                &mut tap_uid_cf,
                &mut sub_dict,
                &mut taps_array,
                &mut agg_name_cf,
                &mut agg_uid_cf,
                &mut agg_dict,
                &mut aggregate_id,
                &mut io_proc_id,
            )
        };
        return None;
    }

    // 12. Attach the IOProc and start the aggregate so the callback fires.
    let ctx = Box::into_raw(Box::new(CaptureContext {
        fmt,
        ring: MonoRing::new(),
    }));
    let mut proc_id: Option<IOProcFn> = None;
    let status =
        unsafe { (api.create_io_proc_id)(aggregate_id, io_proc, ctx as *mut c_void, &mut proc_id) };
    if status != 0 || proc_id.is_none() {
        // CoreAudio never took the client data, so the context is ours to
        // free; everything else unwinds through the trackers.
        unsafe { drop(Box::from_raw(ctx)) };
        bail!();
    }
    io_proc_id = proc_id;
    let status = unsafe { (api.device_start)(aggregate_id, proc_id) };
    if status != 0 {
        // The aggregate never started, so the attached IOProc cannot fire:
        // freeing the context first is safe, and cleanup detaches the
        // (still silent) IOProc as part of the unwind.
        unsafe { drop(Box::from_raw(ctx)) };
        bail!();
    }

    Some(CaptureSetup {
        api,
        tap_id,
        aggregate_id,
        io_proc_id,
        ctx,
        fmt,
    })
}

/// Unwinds every resource still live after a setup failure. Each parameter is
/// nulled once released so a later call is a no-op; the success path never
/// calls this (the resources move into [`CaptureSetup`] instead).
///
/// # Safety
/// `api` must be initialised; the pointers must be the ones setup created (or
/// null).
#[allow(clippy::too_many_arguments)]
unsafe fn cleanup(
    api: &CoreAudioApi,
    tap_desc: &mut *mut c_void,
    tap_id: &mut AudioObjectID,
    tap_uid_cf: &mut *mut c_void,
    sub_dict: &mut *mut c_void,
    taps_array: &mut *mut c_void,
    agg_name_cf: &mut *mut c_void,
    agg_uid_cf: &mut *mut c_void,
    agg_dict: &mut *mut c_void,
    aggregate_id: &mut AudioObjectID,
    io_proc_id: &mut Option<IOProcFn>,
) {
    // SAFETY: the caller guarantees every tracker is a live resource or
    // null, and the api is fully initialised.
    unsafe {
        if *aggregate_id != 0 {
            if let Some(ip) = io_proc_id.take() {
                let _ = (api.destroy_io_proc_id)(*aggregate_id, Some(ip));
            }
            let _ = (api.destroy_aggregate_device)(*aggregate_id);
            *aggregate_id = 0;
        }
        if !agg_dict.is_null() {
            (api.cf_release)(*agg_dict);
            *agg_dict = ptr::null_mut();
        }
        if !agg_name_cf.is_null() {
            (api.cf_release)(*agg_name_cf);
            *agg_name_cf = ptr::null_mut();
        }
        if !agg_uid_cf.is_null() {
            (api.cf_release)(*agg_uid_cf);
            *agg_uid_cf = ptr::null_mut();
        }
        if !taps_array.is_null() {
            (api.cf_release)(*taps_array);
            *taps_array = ptr::null_mut();
        }
        if !sub_dict.is_null() {
            (api.cf_release)(*sub_dict);
            *sub_dict = ptr::null_mut();
        }
        if !tap_uid_cf.is_null() {
            (api.cf_release)(*tap_uid_cf);
            *tap_uid_cf = ptr::null_mut();
        }
        if *tap_id != 0 {
            let _ = (api.destroy_process_tap)(*tap_id);
            *tap_id = 0;
        }
        if !tap_desc.is_null() {
            let sel_release = (api.sel_register_name)(cstr(b"release\0"));
            (api.msg_release)(*tap_desc, sel_release);
            *tap_desc = ptr::null_mut();
        }
    }
}

/// Stops the aggregate, destroys the IOProc, tears the devices down and frees
/// the capture context. Called once by the worker after the stop flag is set;
/// the IOProc is guaranteed silent by the time `ctx` is freed.
///
/// # Safety
/// The fields of `setup` must be the live resources setup created.
unsafe fn teardown(setup: &CaptureSetup) {
    let api = &setup.api;
    // SAFETY: the worker calls this exactly once, after the stop flag is
    // set; stopping and destroying the IOProc first guarantees no callback
    // can run against the context freed below.
    unsafe {
        if setup.aggregate_id != 0 {
            if let Some(ip) = setup.io_proc_id {
                let _ = (api.device_stop)(setup.aggregate_id, Some(ip));
                let _ = (api.destroy_io_proc_id)(setup.aggregate_id, Some(ip));
            }
            let _ = (api.destroy_aggregate_device)(setup.aggregate_id);
        }
        if setup.tap_id != 0 {
            let _ = (api.destroy_process_tap)(setup.tap_id);
        }
        drop(Box::from_raw(setup.ctx));
    }
}

/// Worker loop: drain the SPSC ring into the shared pipeline. An empty ring
/// after a poll window feeds one window of zeros so silence, pauses and a
/// stalled tap decay the spectrum instead of freezing it. Mirrors the WASAPI
/// worker's timing-line format exactly.
fn run_capture(
    setup: CaptureSetup,
    stop: Arc<AtomicBool>,
    on_bands: impl Fn(Vec<f32>, Instant) + Send + 'static,
) {
    let fmt = setup.fmt;
    let mut pipeline = SpectrumPipeline::with_sample_rate(fmt.sample_rate);
    let mut log = open_timing_log();
    log_timing_line(
        &mut log,
        &format!("vis worker_start wall={:.6}", wall_secs()),
    );
    let poll_samples = ((POLL.as_secs_f64() * f64::from(fmt.sample_rate)) as usize).max(1);
    let drain_cap = poll_samples.saturating_mul(16).max(4096);
    let mut last_read_end: Option<Instant> = None;
    let mut last_emit: Option<Instant> = None;
    let mut mono: Vec<f32> = Vec::with_capacity(8192);
    while !stop.load(Ordering::Relaxed) {
        let read_start = Instant::now();
        mono.clear();
        unsafe { (*(setup.ctx)).ring.drain(&mut mono, drain_cap) };
        let read_end = Instant::now();
        let read_us = read_end.duration_since(read_start).as_secs_f64() * 1e6;
        let gap_us = last_read_end
            .map(|t| read_end.duration_since(t).as_secs_f64() * 1e6)
            .unwrap_or(-1.0);
        last_read_end = Some(read_end);
        if mono.is_empty() {
            // Nothing arrived within one window: wait it out, then decide
            // whether this is true silence (or a stalled tap) and feed zeros.
            thread::sleep(POLL);
            if stop.load(Ordering::Relaxed) {
                break;
            }
            mono.clear();
            unsafe { (*(setup.ctx)).ring.drain(&mut mono, drain_cap) };
            if mono.is_empty() {
                mono.resize(poll_samples, 0.0);
            }
        }
        let feed_start = Instant::now();
        pipeline.feed_mono(&mono, &mut |bands, _| {
            let emit = Instant::now();
            let feed_us = feed_start.elapsed().as_secs_f64() * 1e6;
            let hop_us = last_emit
                .map(|t| emit.duration_since(t).as_secs_f64() * 1e6)
                .unwrap_or(-1.0);
            last_emit = Some(emit);
            log_timing_line(
                &mut log,
                &format!(
                    "vis worker wall={:.6} read_us={read_us:.0} gap_us={gap_us:.0} feed_us={feed_us:.0} hop_us={hop_us:.0}",
                    wall_secs()
                ),
            );
            on_bands(bands, emit);
        });
    }
    unsafe { teardown(&setup) };
    log_timing_line(
        &mut log,
        &format!("vis worker_stop wall={:.6}", wall_secs()),
    );
}

/// Starts macOS capture off the UI thread and returns a handle, or `None`
/// when the platform cannot provide one (old macOS without process taps, a
/// missing symbol, an unsupported tap format). Playback is independent either
/// way. The setup is synchronous so `None` means "capture unavailable" and
/// the app can toast once.
pub fn spawn_capture(
    pid: u32,
    on_bands: impl Fn(Vec<f32>, Instant) + Send + 'static,
) -> Option<VisualizerHandle> {
    let setup = setup(pid)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let join: JoinHandle<()> = thread::Builder::new()
        .name("volna-visualizer".into())
        .spawn(move || run_capture(setup, stop_worker, on_bands))
        .ok()?;
    Some(VisualizerHandle::in_process(stop, join))
}

#[cfg(test)]
mod tests {
    use super::{MonoRing, RING_CAP};

    #[test]
    fn boolean_objects_match_exported_core_foundation_values() {
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            static kCFBooleanTrue: *mut std::ffi::c_void;
            static kCFBooleanFalse: *mut std::ffi::c_void;
        }
        let Some(api) = super::load_api() else { return }; // older macOS
        unsafe {
            assert_eq!(api.bool_true, kCFBooleanTrue);
            assert_eq!(api.bool_false, kCFBooleanFalse);
        }
    }

    #[test]
    fn ring_round_trips_samples_in_order() {
        let ring = MonoRing::new();
        let input: Vec<f32> = (0..1000).map(|i| i as f32 / 1000.0).collect();
        ring.push(&input);
        let mut out = Vec::new();
        ring.drain(&mut out, usize::MAX);
        assert_eq!(out, input);
    }

    #[test]
    fn ring_drops_the_newest_when_full() {
        let ring = MonoRing::new();
        // Fill past capacity: only the first RING_CAP samples survive.
        let input: Vec<f32> = (0..RING_CAP + 500).map(|i| i as f32).collect();
        ring.push(&input);
        let mut out = Vec::new();
        ring.drain(&mut out, usize::MAX);
        assert_eq!(out.len(), RING_CAP);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[RING_CAP - 1], (RING_CAP - 1) as f32);
    }

    #[test]
    fn ring_drain_respects_the_max() {
        let ring = MonoRing::new();
        let input: Vec<f32> = (0..500).map(|i| i as f32).collect();
        ring.push(&input);
        let mut out = Vec::new();
        ring.drain(&mut out, 100);
        assert_eq!(out.len(), 100);
        // A second drain picks up where the first stopped.
        let mut rest = Vec::new();
        ring.drain(&mut rest, usize::MAX);
        assert_eq!(rest.len(), 400);
        assert_eq!(rest[0], 100.0);
    }

    #[test]
    fn ring_empty_drain_is_inert() {
        let ring = MonoRing::new();
        let mut out = Vec::new();
        ring.drain(&mut out, 10);
        assert!(out.is_empty());
    }
}
