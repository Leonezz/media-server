//! Some Apple GPU drivers expose cumulative Metal time under AppUsage.
//! This property isn't part of the Metal API. Treat missing or changed
//! shapes as unavailable and keep the documented allocation count separate.
use std::ptr;

use core_foundation::{
    array::CFArray,
    base::{CFType, TCFType},
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use io_kit_sys::{
    IOIteratorNext, IOObjectConformsTo, IOObjectRelease, IORegistryEntryCreateCFProperty,
    IORegistryEntryGetChildIterator, IORegistryEntryGetRegistryEntryID, IORegistryEntryIDMatching,
    IOServiceGetMatchingService, types::io_object_t,
};
use objc2_metal::{MTLCopyAllDevices, MTLDevice};

use super::Gpu;

pub(super) fn sample() -> Gpu {
    let mut gpu = Gpu::default();
    let owner = format!("pid {},", std::process::id());
    for device in MTLCopyAllDevices().iter() {
        let allocated = device.currentAllocatedSize() as u64;
        gpu.add_bytes(allocated);
        if allocated > 0 {
            read_clients(device.registryID(), &owner, &mut gpu);
        }
    }
    gpu
}

// Each successful match, iterator and IOIteratorNext returns one owned port.
struct Port(io_object_t);

impl Drop for Port {
    fn drop(&mut self) {
        // SAFETY: ownership does not escape this sample.
        unsafe {
            IOObjectRelease(self.0);
        }
    }
}

impl Port {
    fn property(&self, key: &CFString) -> Option<CFType> {
        // SAFETY: Create returns an owned CF object or NULL. Dynamic types are
        // checked before accessing the string, array, dictionary and number.
        unsafe {
            let value =
                IORegistryEntryCreateCFProperty(self.0, key.as_concrete_TypeRef(), ptr::null(), 0);
            (!value.is_null()).then(|| CFType::wrap_under_create_rule(value))
        }
    }
}

fn read_clients(device: u64, owner: &str, gpu: &mut Gpu) {
    let creator = CFString::new("IOUserClientCreator");
    // SAFETY: the matching service consumes the dictionary. All other
    // non-null returned ports are released by Port, including early returns.
    unsafe {
        let query = IORegistryEntryIDMatching(device);
        if query.is_null() {
            return;
        }
        let service = IOServiceGetMatchingService(0, query);
        if service == 0 {
            return;
        }
        let service = Port(service);
        let mut cursor = 0;
        if IORegistryEntryGetChildIterator(service.0, c"IOService".as_ptr(), &mut cursor) != 0 {
            return;
        }
        let cursor = Port(cursor);
        loop {
            let handle = IOIteratorNext(cursor.0);
            if handle == 0 {
                break;
            }
            let child = Port(handle);
            if IOObjectConformsTo(handle, c"AGXDeviceUserClient".as_ptr()) == 0 {
                continue;
            }
            let mut id = 0;
            if child
                .property(&creator)
                .and_then(|value| value.downcast::<CFString>())
                .is_some_and(|name| name.to_string().starts_with(owner))
                && IORegistryEntryGetRegistryEntryID(handle, &mut id) == 0
                && let Some(data) = child.property(&CFString::new("AppUsage"))
                && let Some(nanos) = metal_time(&data)
            {
                gpu.times.insert(id.to_string(), nanos);
            }
        }
    }
}

fn metal_time(value: &CFType) -> Option<u64> {
    let key = CFString::new("accumulatedGPUTime");
    value
        .downcast::<CFArray>()?
        .get_all_values()
        .into_iter()
        .filter_map(|entry| {
            // SAFETY: CF collections in an IORegistry property contain CF objects
            // owned by the parent collection. Retain each while inspecting it.
            let object = unsafe { CFType::wrap_under_get_rule(entry) };
            let fields = object.downcast::<CFDictionary>()?;
            let field = fields.find(key.as_CFTypeRef())?;
            let number = unsafe { CFType::wrap_under_get_rule(*field) };
            number.downcast::<CFNumber>()?.to_i64()?.try_into().ok()
        })
        .reduce(u64::saturating_add)
}
