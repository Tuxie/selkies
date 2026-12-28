/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The node an instrument is in PipeWire's graph: an `Audio/Source` with one port a channel.
//!
//! It is a `pw_stream`, which PipeWire wraps in its converter: the capture's rate need not be the
//! graph's, and `pw_stream_set_rate` can make the stream a little faster or slower as it plays.
//! The library is looked for as the program runs and is never a requirement; one without that
//! function, which is older than 1.4, is as good as none.
//!
//! The ports are marked physical, which is what JACK programs look for when they connect their
//! inputs by themselves. The process callback runs on PipeWire's real-time thread; all it does is
//! to read the buffer (`ring.rs`), which neither allocates nor waits.

use std::cell::UnsafeCell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use libloading::Library;

use super::InstrumentFormat;
use super::ring::Reader;

const LIBRARY: &str = "libpipewire-0.3.so.0";
/// How long a new node may take to reach the graph.
const CONNECT: Duration = Duration::from_secs(3);
/// PipeWire's resampling quality, of 0 to 14: its own default, which delays the sound by about
/// 0.6 ms at 48 kHz, where a host set up for the best sound has it wait for 2 ms and more.
const QUALITY: u32 = 4;

/// `PW_DIRECTION_OUTPUT` and `PW_ID_ANY`.
const OUTPUT: c_int = 1;
const ANY: u32 = u32::MAX;
/// `PW_STREAM_FLAG_MAP_BUFFERS` and `_RT_PROCESS`.
const FLAGS: c_int = 1 << 2 | 1 << 4;
/// `PW_STREAM_STATE_UNCONNECTED` and `_PAUSED`; an error is below both.
const UNCONNECTED: c_int = 0;
const PAUSED: c_int = 2;

type Handle = *mut c_void;

macro_rules! functions {
    ($($name:ident: fn($($arg:ty),*) $(-> $out:ty)?;)*) => {
        /// The functions that are taken from the library.
        #[derive(Clone, Copy)]
        struct Functions { $($name: unsafe extern "C" fn($($arg),*) $(-> $out)?,)* }

        impl Functions {
            /// # Safety
            /// `library` is PipeWire's, whose functions have these arguments.
            unsafe fn of(library: &Library) -> Result<Self, String> {
                // SAFETY: the caller's, for each of them.
                Ok(Self { $($name: *unsafe { library.get(concat!(stringify!($name), "\0")) }
                    .map_err(|_| format!("PipeWire 1.4 or later is needed (no {})", stringify!($name)))?,)* })
            }
        }
    };
}

functions! {
    pw_init: fn(*mut c_int, *mut *mut *mut c_char);
    pw_properties_new_string: fn(*const c_char) -> Handle;
    pw_thread_loop_new: fn(*const c_char, *const c_void) -> Handle;
    pw_thread_loop_get_loop: fn(Handle) -> Handle;
    pw_thread_loop_start: fn(Handle) -> c_int;
    pw_thread_loop_stop: fn(Handle);
    pw_thread_loop_destroy: fn(Handle);
    pw_context_new: fn(Handle, Handle, usize) -> Handle;
    pw_context_connect: fn(Handle, Handle, usize) -> Handle;
    pw_context_destroy: fn(Handle);
    pw_stream_new: fn(Handle, *const c_char, Handle) -> Handle;
    pw_stream_add_listener: fn(Handle, *mut Hook, *const Events, *mut c_void);
    pw_stream_connect: fn(Handle, c_int, u32, c_int, *mut *const c_void, u32) -> c_int;
    pw_stream_dequeue_buffer: fn(Handle) -> *mut Buffer;
    pw_stream_queue_buffer: fn(Handle, *mut Buffer) -> c_int;
    pw_stream_set_rate: fn(Handle, f64) -> c_int;
    pw_stream_destroy: fn(Handle);
}

/// `struct spa_hook`, which the library writes.
#[repr(C)]
struct Hook([*mut c_void; 6]);

/// `struct pw_stream_events`, of its first version.
#[repr(C)]
struct Events {
    version: u32,
    destroy: Option<extern "C" fn()>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<extern "C" fn()>,
    io_changed: Option<extern "C" fn()>,
    param_changed: Option<extern "C" fn()>,
    add_buffer: Option<extern "C" fn()>,
    remove_buffer: Option<extern "C" fn()>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<extern "C" fn()>,
}

static EVENTS: Events = Events {
    version: 0,
    destroy: None,
    state_changed: Some(state_changed),
    control_info: None,
    io_changed: None,
    param_changed: None,
    add_buffer: None,
    remove_buffer: None,
    process: Some(process),
    drained: None,
};

/// `struct pw_buffer`, up to what is read of it.
#[repr(C)]
struct Buffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut Data,
}

#[repr(C)]
struct Data {
    kind: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut Chunk,
}

#[repr(C)]
struct Chunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

/// The library, once it was found, or why it is not used.
fn functions() -> Result<Functions, String> {
    static FOUND: OnceLock<Result<Functions, String>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            // SAFETY: what the library runs as it is loaded needs nothing of us. It is never let
            // go of, as its own globals may be in use for as long as the process runs.
            let library = unsafe { Library::new(LIBRARY) }
                .map_err(|_| "PipeWire is not installed".to_string())?;
            let library: &'static Library = Box::leak(Box::new(library));
            // SAFETY: the library has this name for this interface alone.
            let functions = unsafe { Functions::of(library) }?;
            // SAFETY: it may be given no arguments of the program.
            unsafe { (functions.pw_init)(ptr::null_mut(), ptr::null_mut()) };
            Ok(functions)
        })
        .clone()
}

/// Whether there is a library that will do, or why not.
pub(crate) fn supported() -> Result<(), String> {
    functions().map(drop)
}

/// State shared with the stream's callbacks.
struct Shared {
    functions: Functions,
    channels: usize,
    stream: AtomicPtr<c_void>,
    state: AtomicI32,
    /// The process callback's alone.
    reader: UnsafeCell<Reader>,
}

/// Follow the stream's state.
///
/// # Safety
/// `data` is the node's [`Shared`], which outlives the stream, and `error` a C string or null.
unsafe extern "C" fn state_changed(
    data: *mut c_void,
    _old: c_int,
    new: c_int,
    error: *const c_char,
) {
    // SAFETY: the caller's, and no field another thread changes is read but the atomic ones.
    let state = unsafe { &(*data.cast::<Shared>()).state };
    state.store(new, Ordering::Release);
    if new < UNCONNECTED {
        let reason = if error.is_null() {
            "no reason given".into()
        } else {
            // SAFETY: the caller's.
            unsafe { CStr::from_ptr(error) }.to_string_lossy()
        };
        elog!("[pcmflux] The instrument's PipeWire node failed: {reason}");
    }
}

/// Hand the graph as much sound as it asks for, and set how fast it is to read on. The rate is set
/// every time, since PipeWire may exchange what it is kept in, and with it the converter always
/// takes the same, delayed way. It is a ratio of output to input, which is what the buffer gives:
/// above 1.0 the graph reads the sound more slowly.
///
/// # Safety
/// `data` is the node's [`Shared`], which outlives the stream. PipeWire runs one cycle of a stream
/// at a time.
unsafe extern "C" fn process(data: *mut c_void) {
    // SAFETY: the caller's. A buffer that was handed out is whole, and nobody else's until it is
    // given back; `MAP_BUFFERS` has its memory in place, of `maxsize` bytes, and the format has it
    // in floats.
    unsafe {
        let shared = &*data.cast::<Shared>();
        let stream = shared.stream.load(Ordering::Acquire);
        if stream.is_null() {
            return;
        }
        let buffer = (shared.functions.pw_stream_dequeue_buffer)(stream);
        if buffer.is_null() {
            return;
        }
        let whole = &*(*buffer).buffer;
        if whole.n_datas > 0 && !(*whole.datas).data.is_null() {
            let data = &*whole.datas;
            let stride = shared.channels * size_of::<f32>();
            let room = data.maxsize as usize / stride;
            let wanted = usize::try_from((*buffer).requested).unwrap_or(0);
            let frames = if wanted == 0 { room } else { wanted.min(room) };
            let samples = frames * shared.channels;
            let out = std::slice::from_raw_parts_mut(data.data.cast(), samples);
            let rate = (*shared.reader.get()).fill(out, Instant::now());
            (shared.functions.pw_stream_set_rate)(stream, rate);
            *data.chunk = Chunk {
                offset: 0,
                size: (frames * stride) as u32,
                stride: stride as i32,
                flags: 0,
            };
        }
        (shared.functions.pw_stream_queue_buffer)(stream, buffer);
    }
}

/// The place of each channel, by the numbers of `enum spa_audio_channel`: one is mono, two are left
/// and right, and more are inputs of a sound card, numbered rather than placed.
fn places(channels: usize) -> Vec<u32> {
    match channels {
        1 => vec![2],
        2 => vec![3, 4],
        _ => (0x1000..).take(channels).collect(),
    }
}

/// The format as the library reads it (`SPA_PARAM_EnumFormat`): interleaved floats of this
/// processor.
fn format_pod(format: InstrumentFormat) -> Vec<u64> {
    let places = places(format.channels);
    let channels = places.len() as u32;
    let float = if cfg!(target_endian = "little") {
        0x11b
    } else {
        0x11c
    };
    let mut words: Vec<u32> = vec![0, 15, 0x4_0003, 3];
    for (key, kind, value) in [
        (1, 3, 1),
        (2, 3, 1),
        (0x1_0001, 3, float),
        (0x1_0003, 4, format.rate),
        (0x1_0004, 4, channels),
    ] {
        words.extend([key, 0, 4, kind, value, 0]);
    }
    words.extend([0x1_0005, 0, 8 + 4 * channels, 13, 4, 3]);
    words.extend(places);
    if !words.len().is_multiple_of(2) {
        words.push(0);
    }
    words[0] = 4 * (words.len() as u32 - 2);
    let pair = |[a, b]: &[u32; 2]| {
        let [a, b] = [a.to_ne_bytes(), b.to_ne_bytes()];
        u64::from_ne_bytes([a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]])
    };
    words.as_chunks().0.iter().map(pair).collect()
}

/// An instrument's node in the graph; dropping it takes it out.
pub(crate) struct Node {
    functions: Functions,
    main: Handle,
    context: Handle,
    stream: Handle,
    _hook: Box<Hook>,
    shared: Box<Shared>,
}

// SAFETY: the PipeWire objects are used as the node is made and, once the loop's thread is over, as
// it is dropped; between the two only the shared state's atomics are read.
unsafe impl Send for Node {}

impl Node {
    /// Connect to the PipeWire daemon and publish the source `reader` fills.
    pub fn open(format: InstrumentFormat, frames: usize, reader: Reader) -> Result<Node, String> {
        let functions = functions()?;
        // SAFETY: the name is a string, and no properties are given.
        let main =
            unsafe { (functions.pw_thread_loop_new)(c"pcmflux-instrument".as_ptr(), ptr::null()) };
        if main.is_null() {
            return Err("pw_thread_loop_new failed".into());
        }
        let mut node = Node {
            functions,
            main,
            context: ptr::null_mut(),
            stream: ptr::null_mut(),
            _hook: Box::new(Hook([ptr::null_mut(); 6])),
            shared: Box::new(Shared {
                functions,
                channels: format.channels,
                stream: AtomicPtr::new(ptr::null_mut()),
                state: AtomicI32::new(UNCONNECTED),
                reader: UnsafeCell::new(reader),
            }),
        };
        node.connect(format, frames)?;
        let deadline = Instant::now() + CONNECT;
        loop {
            match node.shared.state.load(Ordering::Acquire) {
                PAUSED.. => return Ok(node),
                ..UNCONNECTED => return Err("the node was refused".into()),
                _ if Instant::now() >= deadline => return Err("the daemon does not answer".into()),
                _ => thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    /// Make the stream, and begin the loop's thread last, so that nobody else uses any of it
    /// before.
    fn connect(&mut self, format: InstrumentFormat, frames: usize) -> Result<(), String> {
        let functions = self.functions;
        let properties = CString::new(format!(
            "{{ media.class = Audio/Source node.name = selkies-instrument \
             node.description = \"Selkies Instrument\" node.virtual = true node.physical = true \
             node.latency = {frames}/{} priority.session = 1 resample.quality = {QUALITY} }}",
            format.rate
        ))
        .map_err(|err| err.to_string())?;
        let pod = format_pod(format);
        let mut formats = [pod.as_ptr().cast::<c_void>()];
        // SAFETY: the properties are the library's once they are given to it. The hook and the
        // shared state stay where they are until the stream is destroyed, and the events are there
        // for good. A connection belongs to its context.
        unsafe {
            let main_loop = (functions.pw_thread_loop_get_loop)(self.main);
            self.context = (functions.pw_context_new)(main_loop, ptr::null_mut(), 0);
            if self.context.is_null() {
                return Err("pw_context_new failed".into());
            }
            let core = (functions.pw_context_connect)(self.context, ptr::null_mut(), 0);
            if core.is_null() {
                return Err("no PipeWire daemon reachable".into());
            }
            let properties = (functions.pw_properties_new_string)(properties.as_ptr());
            self.stream =
                (functions.pw_stream_new)(core, c"Selkies Instrument".as_ptr(), properties);
            if self.stream.is_null() {
                return Err("pw_stream_new failed".into());
            }
            self.shared.stream.store(self.stream, Ordering::Release);
            (functions.pw_stream_add_listener)(
                self.stream,
                &raw mut *self._hook,
                &raw const EVENTS,
                (&raw mut *self.shared).cast(),
            );
            let formats = formats.as_mut_ptr();
            let told = (functions.pw_stream_connect)(self.stream, OUTPUT, ANY, FLAGS, formats, 1);
            if told < 0 {
                return Err(format!("pw_stream_connect failed ({told})"));
            }
            if (functions.pw_thread_loop_start)(self.main) < 0 {
                return Err("pw_thread_loop_start failed".into());
            }
        }
        Ok(())
    }

    /// Whether the node has left the graph.
    pub fn failed(&self) -> bool {
        self.shared.state.load(Ordering::Acquire) <= UNCONNECTED
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let functions = self.functions;
        // SAFETY: the loop's thread is over once it is stopped, so nobody else uses these, and each
        // is destroyed once, before what it belongs to. A context takes its connection along.
        // Destroying the stream takes its node off the real-time thread before the shared state
        // goes.
        unsafe {
            (functions.pw_thread_loop_stop)(self.main);
            if !self.stream.is_null() {
                (functions.pw_stream_destroy)(self.stream);
            }
            if !self.context.is_null() {
                (functions.pw_context_destroy)(self.context);
            }
            (functions.pw_thread_loop_destroy)(self.main);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(format: InstrumentFormat) -> Vec<u32> {
        let bytes: Vec<u8> = format_pod(format)
            .iter()
            .flat_map(|word| word.to_ne_bytes())
            .collect();
        bytes
            .as_chunks()
            .0
            .iter()
            .map(|word| u32::from_ne_bytes(*word))
            .collect()
    }

    /// What `spa_format_audio_raw_build` makes of two channels at 44.1 kHz.
    #[test]
    #[cfg(target_endian = "little")]
    fn the_format_is_as_the_library_writes_it() {
        let format = InstrumentFormat {
            channels: 2,
            rate: 44_100,
        };
        let own = [
            0xa0, 0xf, 0x4_0003, 3, 1, 0, 4, 3, 1, 0, 2, 0, 4, 3, 1, 0, 0x1_0001, 0, 4, 3, 0x11b,
            0, 0x1_0003, 0, 4, 4, 44_100, 0, 0x1_0004, 0, 4, 4, 2, 0, 0x1_0005, 0, 0x10, 13, 4, 3,
            3, 4,
        ];
        assert_eq!(words(format), own);
    }

    #[test]
    fn many_channels_are_numbered() {
        for channels in [3, 8, 32] {
            let words = words(InstrumentFormat {
                channels,
                rate: 48_000,
            });
            assert_eq!(words[0] as usize, 4 * (words.len() - 2));
            let named = &words[40..40 + channels];
            assert!(named.iter().copied().eq((0x1000..).take(channels)));
        }
    }
}
