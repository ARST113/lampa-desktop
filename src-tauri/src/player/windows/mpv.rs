//! Minimal libmpv client API binding for the Windows native player.
//!
//! Adapted from the locally supplied Lampyris `windows/src/mpv.rs` wrapper.
//! This module deliberately keeps ownership on the player worker thread: Mpv
//! is neither shared nor made Send/Sync, and all calls and event waits happen
//! on the thread that also owns the Win32 message pump.

use libloading::Library;
use serde_json::{Map, Number, Value};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;

pub const FORMAT_STRING: c_int = 1;
pub const FORMAT_FLAG: c_int = 3;
pub const FORMAT_INT64: c_int = 4;
pub const FORMAT_DOUBLE: c_int = 5;
pub const FORMAT_NODE: c_int = 6;
const FORMAT_NODE_ARRAY: c_int = 7;
const FORMAT_NODE_MAP: c_int = 8;

pub const EVENT_SHUTDOWN: c_int = 1;
pub const EVENT_LOG_MESSAGE: c_int = 2;
pub const EVENT_START_FILE: c_int = 6;
pub const EVENT_END_FILE: c_int = 7;
pub const EVENT_FILE_LOADED: c_int = 8;
pub const EVENT_VIDEO_RECONFIG: c_int = 17;
pub const EVENT_PLAYBACK_RESTART: c_int = 21;
pub const EVENT_PROPERTY_CHANGE: c_int = 22;

pub const END_FILE_REASON_EOF: c_int = 0;
pub const END_FILE_REASON_ERROR: c_int = 4;

type Handle = *mut c_void;

#[repr(C)]
struct RawEvent {
    event_id: c_int,
    _error: c_int,
    _reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
union RawNodeU {
    string: *mut c_char,
    flag: c_int,
    int64: i64,
    double_: f64,
    list: *mut RawNodeList,
    ba: *mut c_void,
}

#[repr(C)]
struct RawNode {
    u: RawNodeU,
    format: c_int,
}

#[repr(C)]
struct RawNodeList {
    num: c_int,
    values: *mut RawNode,
    keys: *mut *mut c_char,
}

#[repr(C)]
struct RawEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct RawEventEndFile {
    reason: c_int,
    error: c_int,
    playlist_entry_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndFile {
    pub reason: c_int,
    pub error: c_int,
    pub playlist_entry_id: u64,
}

#[repr(C)]
struct RawEventStartFile {
    playlist_entry_id: u64,
}

#[repr(C)]
struct RawEventLog {
    prefix: *const c_char,
    level: *const c_char,
    text: *const c_char,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub id: c_int,
    pub name: String,
    pub log: Option<(String, String, String)>,
    pub property: Option<(String, Value)>,
    pub end_file: Option<EndFile>,
    pub start_file_id: Option<u64>,
}

impl Event {
    fn none() -> Self {
        Self {
            id: 0,
            name: String::new(),
            log: None,
            property: None,
            end_file: None,
            start_file_id: None,
        }
    }
}

struct Fns {
    initialize: unsafe extern "C" fn(Handle) -> c_int,
    terminate_destroy: unsafe extern "C" fn(Handle),
    set_option_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    set_property_string: unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int,
    get_property_string: unsafe extern "C" fn(Handle, *const c_char) -> *mut c_char,
    get_property: unsafe extern "C" fn(Handle, *const c_char, c_int, *mut c_void) -> c_int,
    free: unsafe extern "C" fn(*mut c_void),
    free_node_contents: unsafe extern "C" fn(*mut RawNode),
    command: unsafe extern "C" fn(Handle, *mut *const c_char) -> c_int,
    observe_property: unsafe extern "C" fn(Handle, u64, *const c_char, c_int) -> c_int,
    request_log_messages: unsafe extern "C" fn(Handle, *const c_char) -> c_int,
    wait_event: unsafe extern "C" fn(Handle, f64) -> *mut RawEvent,
    error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    event_name: unsafe extern "C" fn(c_int) -> *const c_char,
}

pub struct Mpv {
    _lib: Library,
    handle: Handle,
    f: Fns,
    destroyed: bool,
}

fn cstring(value: &str) -> Result<CString, String> {
    // Never let an embedded NUL truncate an otherwise valid command silently.
    CString::new(value).map_err(|_| "libmpv strings must not contain embedded NUL".to_string())
}

impl Mpv {
    pub fn load(dll: &Path) -> Result<Self, String> {
        // SAFETY: Library keeps the loaded module alive for every function
        // pointer below, and Mpv::drop destroys the handle before _lib drops.
        let lib =
            unsafe { Library::new(dll).map_err(|error| format!("{}: {error}", dll.display()))? };
        let create: unsafe extern "C" fn() -> Handle = unsafe {
            *lib.get(b"mpv_create\0")
                .map_err(|error| format!("mpv_create: {error}"))?
        };
        let api_version: unsafe extern "C" fn() -> u64 = unsafe {
            *lib.get(b"mpv_client_api_version\0")
                .map_err(|error| format!("mpv_client_api_version: {error}"))?
        };
        let version = unsafe { api_version() };
        if version >> 16 != 2 {
            return Err(format!(
                "unsupported libmpv client API 0x{version:016X}; ABI major 2 is required"
            ));
        }
        let f = Fns {
            initialize: unsafe {
                *lib.get(b"mpv_initialize\0")
                    .map_err(|error| format!("mpv_initialize: {error}"))?
            },
            terminate_destroy: unsafe {
                *lib.get(b"mpv_terminate_destroy\0")
                    .map_err(|error| format!("mpv_terminate_destroy: {error}"))?
            },
            set_option_string: unsafe {
                *lib.get(b"mpv_set_option_string\0")
                    .map_err(|error| format!("mpv_set_option_string: {error}"))?
            },
            set_property_string: unsafe {
                *lib.get(b"mpv_set_property_string\0")
                    .map_err(|error| format!("mpv_set_property_string: {error}"))?
            },
            get_property_string: unsafe {
                *lib.get(b"mpv_get_property_string\0")
                    .map_err(|error| format!("mpv_get_property_string: {error}"))?
            },
            get_property: unsafe {
                *lib.get(b"mpv_get_property\0")
                    .map_err(|error| format!("mpv_get_property: {error}"))?
            },
            free: unsafe {
                *lib.get(b"mpv_free\0")
                    .map_err(|error| format!("mpv_free: {error}"))?
            },
            free_node_contents: unsafe {
                *lib.get(b"mpv_free_node_contents\0")
                    .map_err(|error| format!("mpv_free_node_contents: {error}"))?
            },
            command: unsafe {
                *lib.get(b"mpv_command\0")
                    .map_err(|error| format!("mpv_command: {error}"))?
            },
            observe_property: unsafe {
                *lib.get(b"mpv_observe_property\0")
                    .map_err(|error| format!("mpv_observe_property: {error}"))?
            },
            request_log_messages: unsafe {
                *lib.get(b"mpv_request_log_messages\0")
                    .map_err(|error| format!("mpv_request_log_messages: {error}"))?
            },
            wait_event: unsafe {
                *lib.get(b"mpv_wait_event\0")
                    .map_err(|error| format!("mpv_wait_event: {error}"))?
            },
            error_string: unsafe {
                *lib.get(b"mpv_error_string\0")
                    .map_err(|error| format!("mpv_error_string: {error}"))?
            },
            event_name: unsafe {
                *lib.get(b"mpv_event_name\0")
                    .map_err(|error| format!("mpv_event_name: {error}"))?
            },
        };
        let handle = unsafe { create() };
        if handle.is_null() {
            return Err("mpv_create returned NULL".into());
        }
        Ok(Self {
            _lib: lib,
            handle,
            f,
            destroyed: false,
        })
    }

    pub fn error_string(&self, code: c_int) -> String {
        let pointer = unsafe { (self.f.error_string)(code) };
        if pointer.is_null() {
            return format!("libmpv error {code}");
        }
        // SAFETY: libmpv returns a static NUL-terminated error string.
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }

    fn result(&self, code: c_int, operation: &str) -> Result<(), String> {
        if code < 0 {
            Err(format!("{operation}: {}", self.error_string(code)))
        } else {
            Ok(())
        }
    }

    pub fn option(&self, name: &str, value: &str) -> Result<(), String> {
        if self.destroyed {
            return Err("libmpv is closed".into());
        }
        let name = cstring(name)?;
        let value = cstring(value)?;
        // SAFETY: both strings live for the synchronous call.
        let code =
            unsafe { (self.f.set_option_string)(self.handle, name.as_ptr(), value.as_ptr()) };
        self.result(code, &format!("mpv option {name:?}"))
    }

    pub fn initialize(&self) -> Result<(), String> {
        if self.destroyed {
            return Err("libmpv is closed".into());
        }
        // SAFETY: the handle was returned by mpv_create and is still live.
        let code = unsafe { (self.f.initialize)(self.handle) };
        self.result(code, "mpv_initialize")
    }

    pub fn set_property(&self, name: &str, value: &str) -> Result<(), String> {
        if self.destroyed {
            return Err("libmpv is closed".into());
        }
        let name = cstring(name)?;
        let value = cstring(value)?;
        // SAFETY: both strings live for the synchronous call.
        let code =
            unsafe { (self.f.set_property_string)(self.handle, name.as_ptr(), value.as_ptr()) };
        self.result(code, &format!("mpv property {name:?}"))
    }

    pub fn get_string(&self, name: &str) -> Option<String> {
        if self.destroyed {
            return None;
        }
        let name = cstring(name).ok()?;
        // SAFETY: the returned string belongs to libmpv and is freed below.
        unsafe {
            let pointer = (self.f.get_property_string)(self.handle, name.as_ptr());
            if pointer.is_null() {
                return None;
            }
            let value = CStr::from_ptr(pointer).to_string_lossy().into_owned();
            (self.f.free)(pointer.cast());
            Some(value)
        }
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        if self.destroyed {
            return None;
        }
        let name = cstring(name).ok()?;
        let mut node: RawNode = unsafe { std::mem::zeroed() };
        // SAFETY: node is a valid output object; on success libmpv owns any
        // referenced allocations until free_node_contents is called.
        let code = unsafe {
            (self.f.get_property)(
                self.handle,
                name.as_ptr(),
                FORMAT_NODE,
                (&mut node as *mut RawNode).cast(),
            )
        };
        if code < 0 {
            return None;
        }
        // SAFETY: format and union were initialized by libmpv for this node.
        let value = unsafe { node_to_value(&node) };
        unsafe { (self.f.free_node_contents)(&mut node) };
        Some(value)
    }

    pub fn command(&self, args: &[&str]) -> Result<(), String> {
        if self.destroyed {
            return Err("libmpv is closed".into());
        }
        let owned = args
            .iter()
            .map(|arg| cstring(arg))
            .collect::<Result<Vec<_>, _>>()?;
        let mut pointers: Vec<*const c_char> =
            owned.iter().map(|argument| argument.as_ptr()).collect();
        pointers.push(std::ptr::null());
        // SAFETY: the array and every argument remain live for this sync call.
        let code = unsafe { (self.f.command)(self.handle, pointers.as_mut_ptr()) };
        self.result(
            code,
            &format!("mpv command {}", args.first().copied().unwrap_or("")),
        )
    }

    pub fn observe(&self, properties: &[(&str, c_int)]) -> Result<(), String> {
        for (index, (name, format)) in properties.iter().enumerate() {
            let name = cstring(name)?;
            // SAFETY: name lives for the synchronous registration call.
            let code = unsafe {
                (self.f.observe_property)(self.handle, index as u64 + 1, name.as_ptr(), *format)
            };
            self.result(code, &format!("mpv observe {name:?}"))?;
        }
        Ok(())
    }

    pub fn request_log_messages(&self, level: &str) -> Result<(), String> {
        let level = cstring(level)?;
        // SAFETY: level lives for the synchronous call.
        let code = unsafe { (self.f.request_log_messages)(self.handle, level.as_ptr()) };
        self.result(code, "mpv_request_log_messages")
    }

    /// Wait for and decode one event. Only the owning worker may call this.
    pub fn wait_event(&self, timeout: f64) -> Event {
        if self.destroyed {
            return Event::none();
        }
        // SAFETY: libmpv owns the returned event until the next wait_event call;
        // all referenced data is copied before returning.
        unsafe {
            let event = (self.f.wait_event)(self.handle, timeout);
            if event.is_null() || (*event).event_id == 0 {
                return Event::none();
            }
            let raw = &*event;
            let name_pointer = (self.f.event_name)(raw.event_id);
            let name = if name_pointer.is_null() {
                String::new()
            } else {
                CStr::from_ptr(name_pointer).to_string_lossy().into_owned()
            };
            let mut decoded = Event {
                id: raw.event_id,
                name,
                log: None,
                property: None,
                end_file: None,
                start_file_id: None,
            };
            if raw.data.is_null() {
                return decoded;
            }
            match raw.event_id {
                EVENT_LOG_MESSAGE => {
                    let log = &*raw.data.cast::<RawEventLog>();
                    let text = |pointer: *const c_char| {
                        if pointer.is_null() {
                            String::new()
                        } else {
                            CStr::from_ptr(pointer).to_string_lossy().trim().to_string()
                        }
                    };
                    decoded.log = Some((text(log.prefix), text(log.level), text(log.text)));
                }
                EVENT_END_FILE => decoded.end_file = Some(decode_end_file(raw.data)),
                EVENT_START_FILE => {
                    decoded.start_file_id =
                        Some((*raw.data.cast::<RawEventStartFile>()).playlist_entry_id);
                }
                EVENT_PROPERTY_CHANGE => {
                    let property = &*raw.data.cast::<RawEventProperty>();
                    if !property.name.is_null() {
                        let name = CStr::from_ptr(property.name).to_string_lossy().into_owned();
                        let value = if property.data.is_null() {
                            Value::Null
                        } else {
                            property_value(property)
                        };
                        decoded.property = Some((name, value));
                    }
                }
                _ => {}
            }
            decoded
        }
    }

    pub fn destroy(&mut self) {
        if self.destroyed {
            return;
        }
        self.destroyed = true;
        // SAFETY: this is the sole owner and no libmpv call is in flight.
        unsafe { (self.f.terminate_destroy)(self.handle) };
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        self.destroy();
    }
}

unsafe fn decode_end_file(data: *mut c_void) -> EndFile {
    let end = &*data.cast::<RawEventEndFile>();
    EndFile {
        reason: end.reason,
        error: end.error,
        playlist_entry_id: end.playlist_entry_id,
    }
}

unsafe fn property_value(property: &RawEventProperty) -> Value {
    match property.format {
        FORMAT_FLAG => Value::Bool(*(property.data.cast::<c_int>()) != 0),
        FORMAT_INT64 => Value::from(*(property.data.cast::<i64>())),
        FORMAT_DOUBLE => number(*(property.data.cast::<f64>())),
        FORMAT_STRING => {
            let pointer = *(property.data.cast::<*const c_char>());
            if pointer.is_null() {
                Value::Null
            } else {
                Value::String(CStr::from_ptr(pointer).to_string_lossy().into_owned())
            }
        }
        FORMAT_NODE => node_to_value(property.data.cast::<RawNode>()),
        _ => Value::Null,
    }
}

fn number(value: f64) -> Value {
    Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

unsafe fn node_to_value(node: *const RawNode) -> Value {
    if node.is_null() {
        return Value::Null;
    }
    match (*node).format {
        FORMAT_STRING => {
            let pointer = (*node).u.string;
            if pointer.is_null() {
                Value::Null
            } else {
                Value::String(CStr::from_ptr(pointer).to_string_lossy().into_owned())
            }
        }
        FORMAT_FLAG => Value::Bool((*node).u.flag != 0),
        FORMAT_INT64 => Value::from((*node).u.int64),
        FORMAT_DOUBLE => number((*node).u.double_),
        FORMAT_NODE_ARRAY => {
            let list = (*node).u.list;
            if list.is_null() {
                return Value::Array(Vec::new());
            }
            let count = (*list).num.max(0) as usize;
            Value::Array(
                (0..count)
                    .map(|index| node_to_value((*list).values.add(index)))
                    .collect(),
            )
        }
        FORMAT_NODE_MAP => {
            let list = (*node).u.list;
            let mut result = Map::new();
            if !list.is_null() {
                let count = (*list).num.max(0) as usize;
                for index in 0..count {
                    let key = *(*list).keys.add(index);
                    if key.is_null() {
                        continue;
                    }
                    let key = CStr::from_ptr(key).to_string_lossy().into_owned();
                    result.insert(key, node_to_value((*list).values.add(index)));
                }
            }
            Value::Object(result)
        }
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn end_file_abi_preserves_error_reason_and_playlist_entry_id() {
        assert_eq!(END_FILE_REASON_ERROR, 4);
        let raw = RawEventEndFile {
            reason: END_FILE_REASON_ERROR,
            error: -14,
            playlist_entry_id: 73,
        };
        let decoded = unsafe {
            decode_end_file((&raw as *const RawEventEndFile).cast::<c_void>().cast_mut())
        };
        assert_eq!(
            decoded,
            EndFile {
                reason: END_FILE_REASON_ERROR,
                error: -14,
                playlist_entry_id: 73,
            }
        );
        assert_eq!(std::mem::size_of::<RawEventEndFile>(), 16);
    }

    #[test]
    fn cstring_rejects_embedded_nul_instead_of_truncating() {
        assert!(cstring("valid").is_ok());
        assert!(cstring("truncated\0suffix").is_err());
    }

    #[test]
    fn node_conversion_handles_maps_arrays_flags_and_non_finite_numbers() {
        let missing_key = b"missing\0";
        let key = b"codec\0";
        let text = b"dts\0";
        let number_node = RawNode {
            u: RawNodeU {
                double_: f64::INFINITY,
            },
            format: FORMAT_DOUBLE,
        };
        let text_node = RawNode {
            u: RawNodeU {
                string: text.as_ptr().cast::<c_char>().cast_mut(),
            },
            format: FORMAT_STRING,
        };
        let values = [number_node, text_node];
        let keys = [
            missing_key.as_ptr().cast::<c_char>().cast_mut(),
            key.as_ptr().cast::<c_char>().cast_mut(),
        ];
        let mut list = RawNodeList {
            num: 2,
            values: values.as_ptr().cast_mut(),
            keys: keys.as_ptr().cast_mut(),
        };
        let map = RawNode {
            u: RawNodeU { list: &mut list },
            format: FORMAT_NODE_MAP,
        };
        // SAFETY: all test nodes and their referenced data outlive this call.
        let value = unsafe { node_to_value(&map) };
        assert_eq!(value["codec"], json!("dts"));
        assert_eq!(value["missing"], Value::Null);
        assert_eq!(number(f64::NAN), Value::Null);
        assert_eq!(number(1.5), json!(1.5));
    }
}
