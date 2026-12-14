use crate::{bindings, const_conversions};

bitflags::bitflags! {
    /// Read/write flags, as used with `preadv2` and `pwritev2`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct RwfFlags: i32 {
        const RWF_HIPRI = const_conversions::i32_from_u32(bindings::LINUX_RWF_HIPRI);
        const RWF_DSYNC = const_conversions::i32_from_u32(bindings::LINUX_RWF_DSYNC);
        const RWF_SYNC = const_conversions::i32_from_u32(bindings::LINUX_RWF_SYNC);
        const RWF_NOWAIT = const_conversions::i32_from_u32(bindings::LINUX_RWF_NOWAIT);
        const RWF_APPEND = const_conversions::i32_from_u32(bindings::LINUX_RWF_APPEND);
        const RWF_NOAPPEND = const_conversions::i32_from_u32(bindings::LINUX_RWF_NOAPPEND);
        const RWF_ATOMIC = const_conversions::i32_from_u32(bindings::LINUX_RWF_ATOMIC);
        const RWF_DONTCACHE = const_conversions::i32_from_u32(bindings::LINUX_RWF_DONTCACHE);
        const RWF_NOSIGNAL = const_conversions::i32_from_u32(bindings::LINUX_RWF_NOSIGNAL);
    }
}
