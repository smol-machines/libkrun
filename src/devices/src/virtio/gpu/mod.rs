mod device;
pub mod display;
mod display_replay;
mod edid;
mod protocol;
mod virtio_gpu;
mod worker;

use super::descriptor_utils::Error as DescriptorError;

pub use self::defs::uapi::VIRTIO_ID_GPU as TYPE_GPU;
pub use self::device::{Gpu, GpuState};
pub use self::display_replay::DisplayReplay;

mod defs {
    pub const GPU_DEV_ID: &str = "virtio_gpu";
    pub const NUM_QUEUES: usize = 2;

    #[allow(dead_code)]
    pub mod uapi {
        use vm_memory::ByteValued;

        pub const VIRTIO_F_VERSION_1: u32 = 32;
        pub const VIRTIO_ID_GPU: u32 = 16;

        pub const VIRTIO_GPU_F_VIRGL: u32 = 0;
        pub const VIRTIO_GPU_F_EDID: u32 = 1;
        pub const VIRTIO_GPU_F_RESOURCE_UUID: u32 = 2;
        pub const VIRTIO_GPU_F_RESOURCE_BLOB: u32 = 3;
        pub const VIRTIO_GPU_F_CONTEXT_INIT: u32 = 4;
        /* The following capabilities are not upstreamed. */
        pub const VIRTIO_GPU_F_RESOURCE_SYNC: u32 = 5;
        pub const VIRTIO_GPU_F_CREATE_GUEST_HANDLE: u32 = 6;

        #[derive(Copy, Clone, Debug, Default)]
        #[repr(C)]
        pub struct virtio_gpu_config {
            pub events_read: u32,
            pub events_clear: u32,
            pub num_scanouts: u32,
            pub num_capsets: u32,
        }
        unsafe impl ByteValued for virtio_gpu_config {}
    }
}

#[derive(Debug)]
pub enum GpuError {
    /// Failed to create event fd.
    EventFd(std::io::Error),
    /// Failed to decode incoming command.
    DecodeCommand(std::io::Error),
    /// Error creating Reader for Queue.
    QueueReader(DescriptorError),
    /// Error creating Writer for Queue.
    QueueWriter(DescriptorError),
    /// Error writting to the Queue.
    WriteDescriptor(std::io::Error),
    /// Error reading Guest Memory,
    GuestMemory,
}

type Result<T> = std::result::Result<T, GpuError>;

/// Which virtio-gpu capsets this device can actually serve, as a rutabaga mask.
///
/// 🔴 Passing 0 here means "advertise every capset rutabaga knows about",
/// which puts VIRGL at index 0. A virglrenderer running without OpenGL cannot
/// answer for it: the guest's very first capset query fails — and the guest
/// kernel abandons enumeration on that first failure, never reaching Venus
/// further down the list. Vulkan then finds no GPU and the whole desktop
/// silently falls back to software rendering.
///
/// Advertising only what exists puts Venus at index 0, where the guest looks.
pub fn advertised_capset_mask(virgl_flags: u32) -> u64 {
    const VIRGLRENDERER_NO_VIRGL: u32 = 1 << 7;
    const CAPSET_VENUS: u64 = 1 << 4;
    const CAPSET_CROSS_DOMAIN: u64 = 1 << 5;

    #[cfg(target_os = "macos")]
    {
        // Venus only: this build has no virgl.
        let _ = (virgl_flags, VIRGLRENDERER_NO_VIRGL, CAPSET_CROSS_DOMAIN);
        CAPSET_VENUS
    }
    #[cfg(not(target_os = "macos"))]
    {
        if virgl_flags & VIRGLRENDERER_NO_VIRGL != 0 {
            // OpenGL is off: Venus for Vulkan, plus the cross-domain channels,
            // which need no renderer.
            CAPSET_VENUS | CAPSET_CROSS_DOMAIN
        } else {
            // virgl is present, so index 0 resolves and the full list is
            // enumerable.
            0
        }
    }
}

/// Whether the device runs rutabaga's CPU 2D component
/// (`KRUN_GPU_BACKEND=2d`), the display-only setup that renders no 3D.
pub fn uses_2d_component() -> bool {
    std::env::var("KRUN_GPU_BACKEND").as_deref() == Ok("2d")
}

/// How many capsets the device a guest sees advertises: none for the 2D
/// component, which answers no capset query. Advertising any made the guest
/// driver ask for capset 0, get an error and wait out its 5 s timeout on every
/// boot of a display-only machine.
pub fn device_num_capsets(virgl_flags: u32, two_d: bool) -> u32 {
    if two_d {
        0
    } else {
        advertised_num_capsets(virgl_flags)
    }
}

/// How many capsets the device advertises in its config space, matching
/// [`advertised_capset_mask`] so the guest never queries an index that is not
/// there.
pub fn advertised_num_capsets(virgl_flags: u32) -> u32 {
    let mask = advertised_capset_mask(virgl_flags);
    if mask == 0 {
        // The historical hardcoded count for the "everything" mask.
        5
    } else {
        mask.count_ones()
    }
}

#[cfg(test)]
mod capset_tests {
    use super::{advertised_num_capsets, device_num_capsets};

    /// smolvm#2475's start delay: the 2D component answers no capset, so the
    /// device must advertise none, whatever the flags say.
    #[test]
    fn the_2d_component_advertises_no_capsets() {
        assert_eq!(device_num_capsets(0, true), 0);
        assert_eq!(device_num_capsets(0, false), advertised_num_capsets(0));
        assert!(advertised_num_capsets(0) > 0);
    }
}
