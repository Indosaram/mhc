//! One frame from a ScreenCast PipeWire node: connect over the portal's
//! remote fd, negotiate a packed RGB format, copy the first buffer, quit.
//! Everything PipeWire calls back into lives in one heap `Grab` that
//! outlives the main loop run.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::fmt;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use image::RgbaImage;

use super::ffi::{
    PwBuffer, PwMainLoop, PwStream, PwStreamEvents, SpaHook, SpaPod, PW_STREAM_FLAG_AUTOCONNECT,
    PW_STREAM_FLAG_MAP_BUFFERS, PW_STREAM_STATE_ERROR, PW_VERSION_STREAM_EVENTS,
    SPA_DIRECTION_INPUT, SPA_PARAM_FORMAT,
};
use super::lib::PipeWire;
use super::pixels::to_rgba;
use super::pod::{enum_format, parse_format, Negotiated};

const STREAM_PROPERTIES: &CStr = c"media.type=Video media.category=Capture media.role=Screen";

/// How long a connected stream may stay paused before capture reports a timeout.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a stream gave no frame; the caller decides from it whether the cast is
/// still good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrabError {
    /// The stream connected but sent no frame within [`FIRST_FRAME_TIMEOUT`].
    Timeout,
    /// The stream is alive, but its frame cannot be read.
    Format(String),
    /// The stream or its node failed or ended.
    Stream(String),
    /// The portal's PipeWire remote cannot be reached.
    Connect(String),
}

impl fmt::Display for GrabError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(
                f,
                "PipeWire produced no frame within {}s (capture timeout)",
                FIRST_FRAME_TIMEOUT.as_secs()
            ),
            Self::Format(message) | Self::Stream(message) | Self::Connect(message) => {
                f.write_str(message)
            }
        }
    }
}

struct Grab {
    pipewire: &'static PipeWire,
    main_loop: *mut PwMainLoop,
    stream: *mut PwStream,
    format: Option<Negotiated>,
    result: Option<Result<RgbaImage, GrabError>>,
}

impl Grab {
    fn finish(&mut self, result: Result<RgbaImage, GrabError>) {
        if self.result.is_none() {
            self.result = Some(result);
            // SAFETY: `main_loop` is alive for the whole run that invokes callbacks.
            unsafe { (self.pipewire.main_loop_quit)(self.main_loop) };
        }
    }

    /// Copies the first mapped buffer; `Ok(false)` waits for another one.
    fn take_frame(&mut self, buffer: *mut PwBuffer) -> Result<bool, GrabError> {
        let format = self
            .format
            .ok_or_else(|| GrabError::Format("PipeWire sent a frame before a format".to_owned()))?;
        // SAFETY: PipeWire returns a valid `pw_buffer` from `dequeue` with a
        // `spa_buffer` whose `datas` array has `n_datas` entries.
        let data = unsafe {
            let spa = (*buffer).buffer;
            if spa.is_null() || (*spa).n_datas == 0 {
                return Ok(false);
            }
            &*(*spa).datas
        };
        if data.data.is_null() || data.chunk.is_null() {
            return Err(GrabError::Format(
                "PipeWire frame buffer is not memory-mapped (MAP_BUFFERS)".to_owned(),
            ));
        }
        // SAFETY: `chunk` is non-null and valid while the buffer is dequeued.
        let chunk = unsafe { &*data.chunk };
        let stride = usize::try_from(chunk.stride)
            .map_err(|_| GrabError::Format(format!("unsupported stride {}", chunk.stride)))?;
        let maxsize = data.maxsize as usize;
        let offset = (chunk.offset as usize) % maxsize.max(1);
        let size = (chunk.size as usize).min(maxsize.saturating_sub(offset));
        if size == 0 {
            return Ok(false);
        }
        // SAFETY: with MAP_BUFFERS `data` maps `maxsize` bytes, and
        // `offset + size <= maxsize` by the clamps above.
        let bytes = unsafe { std::slice::from_raw_parts(data.data.cast::<u8>().add(offset), size) };
        self.finish(to_rgba(format, bytes, stride).map_err(GrabError::Format));
        Ok(true)
    }
}

unsafe extern "C" fn on_state(data: *mut c_void, _old: c_int, state: c_int, error: *const c_char) {
    // SAFETY: `data` is the `Grab` registered with the listener.
    let grab = unsafe { &mut *data.cast::<Grab>() };
    if state == PW_STREAM_STATE_ERROR {
        let reason = if error.is_null() {
            "unknown error".to_owned()
        } else {
            // SAFETY: PipeWire passes a NUL-terminated message or null.
            unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned()
        };
        grab.finish(Err(GrabError::Stream(format!(
            "PipeWire stream error: {reason}"
        ))));
    }
}

unsafe extern "C" fn on_param(data: *mut c_void, id: u32, param: *const SpaPod) {
    // SAFETY: `data` is the registered `Grab`.
    let grab = unsafe { &mut *data.cast::<Grab>() };
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: a spa_pod starts with its u32 body size; the whole pod is that
    // plus the 8-byte header, valid for the duration of the callback.
    let pod = unsafe {
        let size = ptr::read_unaligned(param.cast::<u32>()) as usize;
        std::slice::from_raw_parts(param.cast::<u8>(), size + 8)
    };
    match parse_format(pod) {
        Some(format) => grab.format = Some(format),
        None => grab.finish(Err(GrabError::Format(
            "PipeWire negotiated a format this capture cannot read".to_owned(),
        ))),
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    // SAFETY: `data` is the registered `Grab`.
    let grab = unsafe { &mut *data.cast::<Grab>() };
    // SAFETY: `stream` is alive while the loop runs.
    let buffer = unsafe { (grab.pipewire.stream_dequeue_buffer)(grab.stream) };
    if buffer.is_null() {
        return;
    }
    if let Err(error) = grab.take_frame(buffer) {
        grab.finish(Err(error));
    }
    // SAFETY: returns the buffer dequeued above to the same stream.
    unsafe { (grab.pipewire.stream_queue_buffer)(grab.stream, buffer) };
}

static EVENTS: PwStreamEvents = PwStreamEvents {
    version: PW_VERSION_STREAM_EVENTS,
    destroy: None,
    state_changed: Some(on_state),
    control_info: None,
    io_changed: None,
    param_changed: Some(on_param),
    add_buffer: None,
    remove_buffer: None,
    process: Some(on_process),
    drained: None,
    command: None,
    trigger_done: None,
};

pub fn grab_frame(
    pipewire: &'static PipeWire,
    node: u32,
    fd: OwnedFd,
) -> Result<RgbaImage, GrabError> {
    // SAFETY: libpipewire's lifecycle order (loop, context, core, stream;
    // torn down in the opposite order) with each pointer null-checked first.
    // `run_stream` boxes the callback state and hook so their addresses are
    // fixed while PipeWire holds them and destroys the stream before either drops.
    unsafe {
        let main_loop = (pipewire.main_loop_new)(ptr::null());
        if main_loop.is_null() {
            return Err(GrabError::Connect("pw_main_loop_new failed".to_owned()));
        }
        let context =
            (pipewire.context_new)((pipewire.main_loop_get_loop)(main_loop), ptr::null_mut(), 0);
        let outcome = if context.is_null() {
            Err(GrabError::Connect("pw_context_new failed".to_owned()))
        } else {
            let core = (pipewire.context_connect_fd)(context, fd.into_raw_fd(), ptr::null_mut(), 0);
            let outcome = if core.is_null() {
                Err(GrabError::Connect(
                    "PipeWire refused the portal remote".to_owned(),
                ))
            } else {
                let outcome = run_stream(pipewire, main_loop, core, node);
                (pipewire.core_disconnect)(core);
                outcome
            };
            (pipewire.context_destroy)(context);
            outcome
        };
        (pipewire.main_loop_destroy)(main_loop);
        outcome
    }
}

/// # Safety
/// `main_loop` and `core` are live libpipewire objects of the calling thread.
unsafe fn run_stream(
    pipewire: &'static PipeWire,
    main_loop: *mut PwMainLoop,
    core: *mut super::ffi::PwCore,
    node: u32,
) -> Result<RgbaImage, GrabError> {
    // SAFETY: see `grab_frame`; the stream is destroyed before `grab` and
    // `hook` drop at the end of this function.
    unsafe {
        let properties = (pipewire.properties_new_string)(STREAM_PROPERTIES.as_ptr());
        let stream = (pipewire.stream_new)(core, c"senpi-desktop-capture".as_ptr(), properties);
        if stream.is_null() {
            return Err(GrabError::Stream("pw_stream_new failed".to_owned()));
        }
        let mut grab = Box::new(Grab {
            pipewire,
            main_loop,
            stream,
            format: None,
            result: None,
        });
        let mut hook = Box::new(SpaHook::zeroed());
        let grab_ptr: *mut Grab = &mut *grab;
        (pipewire.stream_add_listener)(stream, &mut *hook, &EVENTS, grab_ptr.cast());
        let format = enum_format();
        let mut params = [format.as_ptr().cast::<SpaPod>()];
        let flags = PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS;
        let connected = (pipewire.stream_connect)(
            stream,
            SPA_DIRECTION_INPUT,
            node,
            flags,
            params.as_mut_ptr(),
            1,
        );
        if connected < 0 {
            (pipewire.stream_destroy)(stream);
            return Err(GrabError::Stream(format!(
                "pw_stream_connect failed ({connected})"
            )));
        }
        // A stream that connects but stays paused never invokes a callback that quits the loop, so a
        // first-frame watchdog quits it at the deadline instead; the teardown below stays the single
        // normal path. The sender drops as soon as the loop returns, which ends the wait at once, and
        // the thread is joined before `pw_main_loop_destroy`, so it can never touch a dead loop.
        let timed_out = Arc::new(AtomicBool::new(false));
        let (stop, waiting) = mpsc::channel::<()>();
        let watchdog = {
            let timed_out = Arc::clone(&timed_out);
            let quit = pipewire.main_loop_quit;
            let handle = main_loop as usize;
            std::thread::Builder::new()
                .name("pw-first-frame".into())
                .spawn(move || {
                    if let Err(RecvTimeoutError::Timeout) =
                        waiting.recv_timeout(FIRST_FRAME_TIMEOUT)
                    {
                        timed_out.store(true, Ordering::SeqCst);
                        // `main_loop` stays live here: the caller joins this thread before
                        // `pw_main_loop_destroy`, and quitting is safe from any thread.
                        quit(handle as *mut PwMainLoop);
                    }
                })
                .ok()
        };
        (pipewire.main_loop_run)(main_loop);
        drop(stop);
        if let Some(watchdog) = watchdog {
            let _ = watchdog.join();
        }
        (pipewire.stream_destroy)(stream);
        drop(hook);
        grab.result.take().unwrap_or_else(|| {
            if timed_out.load(Ordering::SeqCst) {
                Err(GrabError::Timeout)
            } else {
                Err(GrabError::Stream(
                    "PipeWire stream ended before producing a frame".to_owned(),
                ))
            }
        })
    }
}
