//! Windows per-process GPU readings via locale-independent PDH English counters.
use std::{ffi::c_void, ptr, sync::Mutex};

use super::{Gpu, wddm_usage};

const ERROR_SUCCESS: u32 = 0;
const PDH_MORE_DATA: u32 = 0x8000_07D2;
const PDH_CSTATUS_VALID_DATA: u32 = 0;
const PDH_CSTATUS_NEW_DATA: u32 = 1;

#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
struct PdhRawCounter {
    c_status: u32,
    time_stamp: FileTime,
    first_value: i64,
    second_value: i64,
    multi_count: u32,
}

#[repr(C)]
struct PdhRawCounterItemW {
    sz_name: *mut u16,
    raw_value: PdhRawCounter,
}

#[link(name = "pdh")]
unsafe extern "system" {
    fn PdhOpenQueryW(data_source: *const u16, user_data: usize, query: *mut isize) -> u32;
    fn PdhAddEnglishCounterW(
        query: isize,
        full_counter_path: *const u16,
        user_data: usize,
        counter: *mut isize,
    ) -> u32;
    fn PdhCollectQueryData(query: isize) -> u32;
    fn PdhGetRawCounterArrayW(
        counter: isize,
        buffer_size: *mut u32,
        item_count: *mut u32,
        item_buffer: *mut c_void,
    ) -> u32;
    fn PdhCloseQuery(query: isize) -> u32;
}

struct PdhQuery(isize);

impl Drop for PdhQuery {
    fn drop(&mut self) {
        // SAFETY: `PdhQuery` uniquely owns an open PDH query handle.
        unsafe {
            PdhCloseQuery(self.0);
        }
    }
}

struct LiveQuery {
    query: PdhQuery,
    committed: Option<isize>,
    dedicated: Option<isize>,
    shared: Option<isize>,
    engines: Option<isize>,
}

static QUERY: Mutex<Option<LiveQuery>> = Mutex::new(None);

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn add_counter(query: isize, path: &str) -> Option<isize> {
    let wide = wide_nul(path);
    let mut counter = 0isize;
    // SAFETY: `query` is open and `wide` is NUL-terminated for the call duration.
    let status = unsafe { PdhAddEnglishCounterW(query, wide.as_ptr(), 0, &mut counter) };
    (status == ERROR_SUCCESS).then_some(counter)
}

fn open_query() -> Option<LiveQuery> {
    let mut handle = 0isize;
    // SAFETY: `handle` receives a newly created PDH query handle on success.
    if unsafe { PdhOpenQueryW(ptr::null(), 0, &mut handle) } != ERROR_SUCCESS {
        return None;
    }
    let query = PdhQuery(handle);
    let committed = add_counter(query.0, r"\GPU Process Memory(*)\Total Committed");
    let dedicated = add_counter(query.0, r"\GPU Process Memory(*)\Dedicated Usage");
    let shared = add_counter(query.0, r"\GPU Process Memory(*)\Shared Usage");
    let engines = add_counter(query.0, r"\GPU Engine(*)\Running Time");
    if committed.is_none() && dedicated.is_none() && shared.is_none() && engines.is_none() {
        return None;
    }
    Some(LiveQuery {
        query,
        committed,
        dedicated,
        shared,
        engines,
    })
}

unsafe fn read_wide_name(ptr: *mut u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: PDH populates NUL-terminated UTF-16 instance names inside `item_buffer`.
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    Some(String::from_utf16_lossy(slice))
}

fn read_array(counter: Option<isize>, prefix: Option<&str>) -> Vec<(String, u64)> {
    let Some(counter) = counter else {
        return Vec::new();
    };
    let mut buffer_size = 0u32;
    let mut item_count = 0u32;
    // SAFETY: Passing NULL queries required buffer size.
    let status = unsafe {
        PdhGetRawCounterArrayW(counter, &mut buffer_size, &mut item_count, ptr::null_mut())
    };
    if status != PDH_MORE_DATA && status != ERROR_SUCCESS {
        return Vec::new();
    }
    if buffer_size == 0 {
        return Vec::new();
    }
    let item_size = std::mem::size_of::<PdhRawCounterItemW>();
    let cap_items = (buffer_size as usize).div_ceil(item_size);
    let mut buffer: Vec<std::mem::MaybeUninit<PdhRawCounterItemW>> = Vec::with_capacity(cap_items);
    buffer.resize_with(cap_items, std::mem::MaybeUninit::uninit);
    let mut alloc_bytes = (cap_items * item_size) as u32;
    // SAFETY: `buffer` is properly aligned for `PdhRawCounterItemW` and at least `buffer_size` bytes.
    let status = unsafe {
        PdhGetRawCounterArrayW(
            counter,
            &mut alloc_bytes,
            &mut item_count,
            buffer.as_mut_ptr().cast::<c_void>(),
        )
    };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }
    let count = (item_count as usize).min(cap_items);
    let items =
        unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<PdhRawCounterItemW>(), count) };
    let mut out = Vec::new();
    for item in items {
        let valid = matches!(
            item.raw_value.c_status,
            PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
        );
        if !valid || item.raw_value.first_value < 0 {
            continue;
        }
        let Some(name) = (unsafe { read_wide_name(item.sz_name) }) else {
            continue;
        };
        let key = match prefix {
            Some(tag) => {
                if let Some((pid_part, rest)) =
                    name.strip_prefix("pid_").and_then(|s| s.split_once('_'))
                {
                    format!("pid_{pid_part}_{tag}_{rest}")
                } else {
                    continue;
                }
            }
            None => name,
        };
        out.push((key, item.raw_value.first_value as u64));
    }
    out
}

pub(super) fn sample() -> Gpu {
    let Ok(mut slot) = QUERY.lock() else {
        return Gpu::default();
    };
    if slot.is_none() {
        *slot = open_query();
    }
    let Some(live) = slot.as_ref() else {
        return Gpu::default();
    };
    // SAFETY: `live.query` is open and exclusively held under `QUERY`.
    if unsafe { PdhCollectQueryData(live.query.0) } != ERROR_SUCCESS {
        *slot = None;
        return Gpu::default();
    }
    let committed = read_array(live.committed, None);
    let mut fallback = read_array(live.dedicated, Some("ded"));
    fallback.extend(read_array(live.shared, Some("shr")));
    let engines = read_array(live.engines, None);
    wddm_usage(
        std::process::id(),
        committed.iter().map(|(k, v)| (k.as_str(), *v)),
        fallback.iter().map(|(k, v)| (k.as_str(), *v)),
        engines.iter().map(|(k, v)| (k.as_str(), *v)),
    )
}
